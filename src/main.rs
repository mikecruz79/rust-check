use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Gauge, List, ListItem, ListState, Paragraph, Wrap},
    Terminal,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::SystemTime;
use std::time::{Duration, Instant};
use std::time::{UNIX_EPOCH};

const BUFFER_SIZE: usize = 64 * 1024; // 64KB buffer

const CACHE_DIR_NAME: &str = "cache";
const CACHE_TTL_SECS: u64 = 7 * 24 * 60 * 60; // 7 dias
const CACHE_MAX_FILES: usize = 2000;

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    path: PathBuf,
    is_dir: bool,
}

fn start_scan(app: &mut App) {
    if app.scan_rx.is_some() {
        return;
    }
    let root = app.work_root.clone();
    let (tx, rx) = mpsc::channel::<ScanMsg>();
    app.scan_rx = Some(rx);
    app.scan_state.running = true;

    thread::spawn(move || {
        let _ = tx.send(ScanMsg::Started);
        let result = scan_dir_recursive(&root, &tx);
        if let Err(e) = result {
            let _ = tx.send(ScanMsg::CachedErr {
                path: root.clone(),
                size: None,
                modified: None,
                message: e.to_string(),
            });
        }
        let _ = tx.send(ScanMsg::Finished);
    });
}

fn scan_dir_recursive(root: &Path, tx: &mpsc::Sender<ScanMsg>) -> io::Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                let _ = tx.send(ScanMsg::CachedErr {
                    path: dir.clone(),
                    size: None,
                    modified: None,
                    message: e.to_string(),
                });
                continue;
            }
        };

        for item in entries {
            let entry = match item {
                Ok(e) => e,
                Err(e) => {
                    let _ = tx.send(ScanMsg::CachedErr {
                        path: dir.clone(),
                        size: None,
                        modified: None,
                        message: e.to_string(),
                    });
                    continue;
                }
            };
            let path = entry.path();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) => {
                    let _ = tx.send(ScanMsg::CachedErr {
                        path: path.clone(),
                        size: None,
                        modified: None,
                        message: e.to_string(),
                    });
                    continue;
                }
            };

            if ft.is_dir() {
                stack.push(path);
                continue;
            }

            if !ft.is_file() {
                continue;
            }

            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    let _ = tx.send(ScanMsg::CachedErr {
                        path: path.clone(),
                        size: None,
                        modified: None,
                        message: e.to_string(),
                    });
                    continue;
                }
            };

            let size = meta.len();
            let modified = meta.modified().ok();
            match compute_sha256_simple(&path) {
                Ok(hash) => {
                    let _ = tx.send(ScanMsg::CachedOk {
                        path,
                        size,
                        modified,
                        hash,
                    });
                }
                Err(e) => {
                    let _ = tx.send(ScanMsg::CachedErr {
                        path,
                        size: Some(size),
                        modified,
                        message: e.to_string(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn compute_sha256_simple(path: &Path) -> io::Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(BUFFER_SIZE, file);
    let mut buffer = vec![0u8; BUFFER_SIZE];
    let mut hasher = Sha256::new();
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    let result = hasher.finalize();
    Ok(hex::encode(result))
}

fn get_cached_hash_if_fresh(app: &App, path: &Path, meta: &fs::Metadata) -> Option<String> {
    let size = meta.len();
    let modified = meta.modified().ok();
    let cached = app.cache.get(path)?;
    if cached.size != size {
        return None;
    }
    if cached.modified.is_some() && modified.is_some() && cached.modified != modified {
        return None;
    }
    cached.hash.clone()
}

fn drain_scan_messages(app: &mut App) {
    let Some(rx) = app.scan_rx.as_ref() else {
        return;
    };

    loop {
        let msg = match rx.try_recv() {
            Ok(m) => m,
            Err(_) => break,
        };
        match msg {
            ScanMsg::Started => {
                app.scan_state.running = true;
            }
            ScanMsg::CachedOk {
                path,
                size,
                modified,
                hash,
            } => {
                app.scan_state.scanned = app.scan_state.scanned.saturating_add(1);
                app.scan_state.cached_ok = app.scan_state.cached_ok.saturating_add(1);
                app.cache.insert(
                    path,
                    CachedFile {
                        size,
                        modified,
                        hash: Some(hash),
                        error: None,
                    },
                );
                // Persistir no cache central
                if let Some(p) = app.cache.keys().last() {
                    if let Some(cached) = app.cache.get(p).and_then(|c| c.hash.clone()) {
                        let _ = store_cache_entry_for_path(p, &cached, None);
                    }
                }
            }
            ScanMsg::CachedErr {
                path,
                size,
                modified,
                message,
            } => {
                app.scan_state.scanned = app.scan_state.scanned.saturating_add(1);
                app.scan_state.errors = app.scan_state.errors.saturating_add(1);
                app.alert = Some(format!("! Problema ao varrer: {} ({})", path.display(), message));
                let path_for_cache = path.clone();
                app.cache.insert(
                    path_for_cache,
                    CachedFile {
                        size: size.unwrap_or(0),
                        modified,
                        hash: None,
                        error: Some(message),
                    },
                );
                if let Some(err) = app.cache.get(&path).and_then(|c| c.error.clone()) {
                    let _ = store_cache_error_for_path(&path, err);
                }
            }
            ScanMsg::Finished => {
                app.scan_state.running = false;
            }
        }
    }

    if !app.scan_state.running {
        app.scan_rx = None;
    }
}

#[derive(Debug, Clone)]
struct ValidationRecord {
    ok: bool,
    hash: Option<String>,
    error: Option<String>,
    validated_at: Instant,
}

#[derive(Debug, Clone)]
struct CachedFile {
    size: u64,
    modified: Option<SystemTime>,
    hash: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CachedFileDisk {
    path: String,
    size: u64,
    modified_unix: Option<u64>,
    hash: Option<String>,
    error: Option<String>,
    last_access_unix: u64,
}

#[derive(Debug, Clone)]
struct ScanState {
    running: bool,
    scanned: u64,
    cached_ok: u64,
    errors: u64,
}

#[derive(Debug, Clone)]
enum Screen {
    SelectDir,
    Browse,
    Validating,
}

#[derive(Debug)]
struct App {
    screen: Screen,
    work_root: PathBuf,
    cwd: PathBuf,
    dir_input: String,
    entries: Vec<Entry>,
    list_state: ListState,
    status: String,
    alert: Option<String>,
    scan_state: ScanState,
    cache_hits: u64,
    cache_root: PathBuf,
    progress_label: String,
    progress_ratio: f64,
    active_validation: Option<PathBuf>,
    results: BTreeMap<PathBuf, ValidationRecord>,
    cache: BTreeMap<PathBuf, CachedFile>,
    validation_rx: Option<mpsc::Receiver<ValidationMsg>>,
    scan_rx: Option<mpsc::Receiver<ScanMsg>>,
}

#[derive(Debug)]
enum ValidationMsg {
    Progress { read: u64, total: u64 },
    Done { path: PathBuf, hash: String, ok: bool },
    Error { path: PathBuf, message: String },
}

#[derive(Debug)]
enum ScanMsg {
    Started,
    CachedOk { path: PathBuf, size: u64, modified: Option<SystemTime>, hash: String },
    CachedErr { path: PathBuf, size: Option<u64>, modified: Option<SystemTime>, message: String },
    Finished,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut app = App::new(cwd);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let run_result = run_app(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    if let Err(e) = run_result {
        eprintln!("Erro: {}", e);
    }

    print_summary(&app);
    Ok(())
}

impl App {
    fn new(cwd: PathBuf) -> Self {
        let mut list_state = ListState::default();
        list_state.select(Some(0));
        let dir_input = cwd.display().to_string();
        Self {
            screen: Screen::SelectDir,
            work_root: cwd.clone(),
            cwd,
            dir_input,
            entries: Vec::new(),
            list_state,
            status: "Selecione um diretório (Enter para aceitar)".to_string(),
            alert: None,
            scan_state: ScanState {
                running: false,
                scanned: 0,
                cached_ok: 0,
                errors: 0,
            },
            cache_hits: 0,
            cache_root: cache_root_dir().unwrap_or_else(|_| PathBuf::from(CACHE_DIR_NAME)),
            progress_label: String::new(),
            progress_ratio: 0.0,
            active_validation: None,
            results: BTreeMap::new(),
            cache: BTreeMap::new(),
            validation_rx: None,
            scan_rx: None,
        }
    }
}

fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<()> {
    let tick_rate = Duration::from_millis(80);

    loop {
        drain_scan_messages(app);
        drain_validation_messages(app);

        // Limpeza leve do cache (sem travar): roda ocasionalmente
        if app.scan_state.scanned % 250 == 0 {
            let _ = cleanup_cache_dir(&app.cache_root);
        }

        terminal.draw(|f| ui(f, app))?;

        if event::poll(tick_rate)? {
            if let Event::Key(key) = event::read()? {
                if handle_key(app, key)? {
                    break;
                }
            }
        }
    }

    Ok(())
}

fn handle_key(app: &mut App, key: KeyEvent) -> io::Result<bool> {
    match key.code {
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => return Ok(true),
        _ => {}
    }

    match app.screen {
        Screen::SelectDir => handle_select_dir(app, key),
        Screen::Browse => handle_browse(app, key),
        Screen::Validating => handle_validating(app, key),
    }
}

fn handle_select_dir(app: &mut App, key: KeyEvent) -> io::Result<bool> {
    match key.code {
        KeyCode::Enter => {
            let chosen = app.dir_input.trim();
            let dir = if chosen.is_empty() {
                app.cwd.clone()
            } else {
                PathBuf::from(chosen)
            };
            match normalize_dir(&dir) {
                Ok(valid) => {
                    app.cwd = valid;
                    app.work_root = app.cwd.clone();
                    app.cache.clear();
                    app.alert = None;
                    app.scan_state = ScanState {
                        running: false,
                        scanned: 0,
                        cached_ok: 0,
                        errors: 0,
                    };
                    app.cache_hits = 0;
                    app.cache_root = cache_root_dir().unwrap_or_else(|_| PathBuf::from(CACHE_DIR_NAME));
                    let _ = fs::create_dir_all(&app.cache_root);
                    let _ = cleanup_cache_dir(&app.cache_root);
                    let _ = preload_cache_index(app);
                    app.status = "Navegue: ↑/k, ↓/j, Enter (abrir/validar), Q/Esc (sair)".to_string();
                    app.screen = Screen::Browse;
                    refresh_entries(app);
                    start_scan(app);
                }
                Err(e) => {
                    app.status = format!("Diretório inválido: {}", e);
                }
            }
        }
        KeyCode::Backspace => {
            app.dir_input.pop();
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.dir_input.clear();
        }
        KeyCode::Char(c) => {
            if !key.modifiers.contains(KeyModifiers::CONTROL) {
                app.dir_input.push(c);
            }
        }
        _ => {}
    }

    Ok(false)
}

fn handle_browse(app: &mut App, key: KeyEvent) -> io::Result<bool> {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            select_prev(&mut app.list_state, app.entries.len());
        }
        KeyCode::Down | KeyCode::Char('j') => {
            select_next(&mut app.list_state, app.entries.len());
        }
        KeyCode::Backspace => {
            if let Some(parent) = app.cwd.parent().map(|p| p.to_path_buf()) {
                app.cwd = parent;
                refresh_entries(app);
            }
        }
        KeyCode::Enter => {
            if let Some(idx) = app.list_state.selected() {
                if let Some(entry) = app.entries.get(idx).cloned() {
                    if entry.is_dir {
                        app.cwd = entry.path;
                        refresh_entries(app);
                    } else {
                        start_validation(app, entry.path)?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(false)
}

fn handle_validating(_app: &mut App, _key: KeyEvent) -> io::Result<bool> {
    Ok(false)
}

fn refresh_entries(app: &mut App) {
    match scan_level(&app.cwd) {
        Ok(entries) => {
            app.entries = entries;
            if app.entries.is_empty() {
                app.list_state.select(None);
            } else {
                app.list_state.select(Some(0));
            }
        }
        Err(e) => {
            app.status = format!("Erro ao listar diretório: {}", e);
            app.entries = Vec::new();
            app.list_state.select(None);
        }
    }
}

fn normalize_dir(dir: &Path) -> io::Result<PathBuf> {
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "não é um diretório"));
    }
    fs::canonicalize(dir).or_else(|_| Ok(dir.to_path_buf()))
}

fn scan_level(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for item in fs::read_dir(dir)? {
        let entry = match item {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let name = entry
            .file_name()
            .to_str()
            .map(|s| s.to_string())
            .unwrap_or_else(|| path.display().to_string());
        let e = Entry { name, path, is_dir };
        if is_dir {
            dirs.push(e);
        } else {
            files.push(e);
        }
    }
    dirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    dirs.extend(files);
    Ok(dirs)
}

fn start_validation(app: &mut App, path: PathBuf) -> io::Result<()> {
    if app.validation_rx.is_some() {
        return Ok(());
    }

    let meta = fs::metadata(&path)?;
    if !meta.is_file() {
        app.status = "Item selecionado não é um arquivo".to_string();
        return Ok(());
    }

    let total = meta.len();
    let cached_hash = get_cached_hash_if_fresh(app, &path, &meta);
    if cached_hash.is_some() {
        app.cache_hits = app.cache_hits.saturating_add(1);
    }
    app.progress_ratio = 0.0;
    app.progress_label = format!("0 / {} bytes", total);
    app.status = format!("Validando SHA256: {}", path.display());
    app.active_validation = Some(path.clone());
    app.screen = Screen::Validating;

    let (tx, rx) = mpsc::channel::<ValidationMsg>();
    app.validation_rx = Some(rx);

    thread::spawn(move || {
        let result = validate_file_with_progress(&path, total, cached_hash.as_deref(), tx.clone());
        if let Err(e) = result {
            let _ = tx.send(ValidationMsg::Error {
                path: path.clone(),
                message: e.to_string(),
            });
        }
    });

    Ok(())
}

fn validate_file_with_progress(
    path: &Path,
    total: u64,
    cached_hash: Option<&str>,
    tx: mpsc::Sender<ValidationMsg>,
) -> io::Result<()> {
    let hash = if let Some(h) = cached_hash {
        let _ = tx.send(ValidationMsg::Progress { read: total, total });
        h.to_string()
    } else {
        compute_sha256_progress(path, total, &tx)?
    };

    // Sem gerar .txt no diretório do usuário: comparamos com hash anterior (se existir)
    let prior = load_cache_entry_for_path(path).ok().flatten();
    let ok = match prior.and_then(|p| p.hash) {
        Some(prev_hash) => prev_hash == hash,
        None => true,
    };

    let _ = store_cache_entry_for_path(path, &hash, None);
    let _ = tx.send(ValidationMsg::Done {
        path: path.to_path_buf(),
        hash,
        ok,
    });
    Ok(())
}

fn compute_sha256_progress(
    path: &Path,
    total: u64,
    tx: &mpsc::Sender<ValidationMsg>,
) -> io::Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(BUFFER_SIZE, file);
    let mut buffer = vec![0u8; BUFFER_SIZE];
    let mut hasher = Sha256::new();
    let mut read_total: u64 = 0;

    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        read_total = read_total.saturating_add(n as u64);
        let _ = tx.send(ValidationMsg::Progress {
            read: read_total,
            total,
        });
    }

    let result = hasher.finalize();
    Ok(hex::encode(result))
}

// Cache em disco (centralizado em ./cache)
fn cache_root_dir() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let base = exe.parent().unwrap_or_else(|| Path::new("."));
    Ok(base.join(CACHE_DIR_NAME))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0))
        .as_secs()
}

fn systemtime_to_unix(t: Option<SystemTime>) -> Option<u64> {
    t.and_then(|x| x.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs()))
}

fn cache_key_for_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    hex::encode(hasher.finalize())
}

fn cache_file_for_path(path: &Path) -> io::Result<PathBuf> {
    let root = cache_root_dir()?;
    Ok(root.join(format!("{}.json", cache_key_for_path(path))))
}

fn load_cache_entry_for_path(path: &Path) -> io::Result<Option<CachedFileDisk>> {
    let p = cache_file_for_path(path)?;
    if !p.exists() {
        return Ok(None);
    }
    let data = fs::read_to_string(&p)?;
    let mut entry: CachedFileDisk = serde_json::from_str(&data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    // Atualiza last_access em memória (persistência fica no store)
    entry.last_access_unix = now_unix();
    Ok(Some(entry))
}

fn store_cache_entry_for_path(path: &Path, hash: &str, error: Option<String>) -> io::Result<()> {
    let meta = fs::metadata(path)?;
    let size = meta.len();
    let modified = meta.modified().ok();

    let entry = CachedFileDisk {
        path: path.to_string_lossy().to_string(),
        size,
        modified_unix: systemtime_to_unix(modified),
        hash: Some(hash.to_string()),
        error,
        last_access_unix: now_unix(),
    };
    let json = serde_json::to_string(&entry)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    let p = cache_file_for_path(path)?;
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(p, json)?;
    Ok(())
}

fn store_cache_error_for_path(path: &Path, message: String) -> io::Result<()> {
    let meta = fs::metadata(path).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified = meta.and_then(|m| m.modified().ok());
    let entry = CachedFileDisk {
        path: path.to_string_lossy().to_string(),
        size,
        modified_unix: systemtime_to_unix(modified),
        hash: None,
        error: Some(message),
        last_access_unix: now_unix(),
    };
    let json = serde_json::to_string(&entry)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    let p = cache_file_for_path(path)?;
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(p, json)?;
    Ok(())
}

fn cleanup_cache_dir(cache_root: &Path) -> io::Result<()> {
    let now = now_unix();
    let mut entries: Vec<(u64, PathBuf)> = Vec::new();

    let read_dir = match fs::read_dir(cache_root) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };

    for item in read_dir.flatten() {
        let p = item.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let data = match fs::read_to_string(&p) {
            Ok(d) => d,
            Err(_) => {
                let _ = fs::remove_file(&p);
                continue;
            }
        };
        let entry: CachedFileDisk = match serde_json::from_str(&data) {
            Ok(e) => e,
            Err(_) => {
                let _ = fs::remove_file(&p);
                continue;
            }
        };

        if now.saturating_sub(entry.last_access_unix) > CACHE_TTL_SECS {
            let _ = fs::remove_file(&p);
            continue;
        }
        entries.push((entry.last_access_unix, p));
    }

    if entries.len() > CACHE_MAX_FILES {
        entries.sort_by_key(|(ts, _)| *ts);
        let to_remove = entries.len().saturating_sub(CACHE_MAX_FILES);
        for (_, p) in entries.into_iter().take(to_remove) {
            let _ = fs::remove_file(p);
        }
    }

    Ok(())
}

fn preload_cache_index(app: &mut App) -> io::Result<()> {
    let root = &app.cache_root;
    let read_dir = match fs::read_dir(root) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };

    for item in read_dir.flatten() {
        let p = item.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let data = match fs::read_to_string(&p) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let entry: CachedFileDisk = match serde_json::from_str(&data) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = PathBuf::from(entry.path);
        app.cache.insert(
            path,
            CachedFile {
                size: entry.size,
                modified: entry
                    .modified_unix
                    .map(|s| UNIX_EPOCH + Duration::from_secs(s)),
                hash: entry.hash,
                error: entry.error,
            },
        );
    }
    Ok(())
}

fn drain_validation_messages(app: &mut App) {
    let Some(rx) = app.validation_rx.take() else {
        return;
    };

    let mut keep_rx = true;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            ValidationMsg::Progress { read, total } => {
                app.progress_ratio = if total == 0 {
                    0.0
                } else {
                    (read as f64 / total as f64).min(1.0)
                };
                app.progress_label = format!("{} / {} bytes", read, total);
            }
            ValidationMsg::Done { path, hash, ok } => {
                app.results.insert(
                    path.clone(),
                    ValidationRecord {
                        ok,
                        hash: Some(hash),
                        error: None,
                        validated_at: Instant::now(),
                    },
                );
                app.status = if ok {
                    format!("✓ Validado: {}", path.display())
                } else {
                    format!("✗ Hash inválido: {}", path.display())
                };
                keep_rx = false;
                app.active_validation = None;
                app.progress_ratio = 0.0;
                app.progress_label.clear();
                app.screen = Screen::Browse;
            }
            ValidationMsg::Error { path, message } => {
                app.results.insert(
                    path.clone(),
                    ValidationRecord {
                        ok: false,
                        hash: None,
                        error: Some(message.clone()),
                        validated_at: Instant::now(),
                    },
                );
                app.status = format!("Erro na validação: {}", message);
                keep_rx = false;
                app.active_validation = None;
                app.progress_ratio = 0.0;
                app.progress_label.clear();
                app.screen = Screen::Browse;
            }
        }
    }

    if keep_rx {
        app.validation_rx = Some(rx);
    }
}

fn select_prev(state: &mut ListState, len: usize) {
    if len == 0 {
        state.select(None);
        return;
    }
    let i = state.selected().unwrap_or(0);
    let next = if i == 0 { len - 1 } else { i - 1 };
    state.select(Some(next));
}

fn select_next(state: &mut ListState, len: usize) {
    if len == 0 {
        state.select(None);
        return;
    }
    let i = state.selected().unwrap_or(0);
    let next = if i + 1 >= len { 0 } else { i + 1 };
    state.select(Some(next));
}

fn ui(f: &mut ratatui::Frame, app: &mut App) {
    let size = f.size();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(size);

    let title = if app.scan_state.errors > 0 {
        "file-hasher !"
    } else {
        "file-hasher"
    };
    let title_style = if app.scan_state.errors > 0 {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let header = Paragraph::new(Line::from(vec![
        Span::styled(title, title_style),
        Span::raw("  |  "),
        Span::raw(format!("Diretório: {}", app.cwd.display())),
    ]))
    .block(Block::default().borders(Borders::ALL).title("Status"));
    f.render_widget(header, chunks[0]);

    match app.screen {
        Screen::SelectDir => {
            let body = Paragraph::new(vec![
                Line::raw("Digite um diretório e pressione Enter."),
                Line::raw("(Enter com campo vazio usa o diretório atual.)"),
                Line::raw(""),
                Line::from(vec![
                    Span::styled("Diretório: ", Style::default().add_modifier(Modifier::BOLD)),
                    Span::raw(app.dir_input.clone()),
                ]),
            ])
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title("Seleção inicial"));
            f.render_widget(body, chunks[1]);
        }
        Screen::Browse | Screen::Validating => {
            let items: Vec<ListItem> = app
                .entries
                .iter()
                .map(|e| {
                    if e.is_dir {
                        ListItem::new(Line::from(vec![
                            Span::raw("📁 "),
                            Span::raw(e.name.clone()),
                        ]))
                    } else {
                        let style = match app.results.get(&e.path).map(|r| r.ok) {
                            Some(true) => Style::default().fg(Color::Green),
                            Some(false) => Style::default().fg(Color::Red),
                            None => Style::default(),
                        };
                        ListItem::new(Line::from(vec![
                            Span::styled("📄 ", style),
                            Span::styled(e.name.clone(), style),
                        ]))
                    }
                })
                .collect();

            let list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Arquivos/Pastas (nível atual)"),
                )
                .highlight_style(
                    Style::default()
                        .add_modifier(Modifier::BOLD)
                        .bg(Color::DarkGray),
                );

            f.render_stateful_widget(list, chunks[1], &mut app.list_state);
        }
    }

    let footer_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(30), Constraint::Length(30)])
        .split(chunks[2]);

    let mut status_lines: Vec<Line> = Vec::new();
    if let Some(alert) = &app.alert {
        status_lines.push(Line::from(Span::styled(
            alert.clone(),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }
    let scan_line = if app.scan_state.running {
        format!(
            "Scan: em andamento | ok={} | erros={} | cache={} | hits={}",
            app.scan_state.cached_ok,
            app.scan_state.errors,
            app.cache.len()
            ,
            app.cache_hits
        )
    } else {
        format!(
            "Scan: concluído | ok={} | erros={} | cache={} | hits={}",
            app.scan_state.cached_ok,
            app.scan_state.errors,
            app.cache.len()
            ,
            app.cache_hits
        )
    };
    status_lines.push(Line::raw(app.status.clone()));
    status_lines.push(Line::raw(scan_line));
    status_lines.push(Line::raw("Atalhos: ↑/k ↓/j Enter validar/abrir  Backspace subir  Q/Esc sair"));

    let status = Paragraph::new(status_lines)
        .block(Block::default().borders(Borders::ALL).title("Mensagem"));
    f.render_widget(status, footer_chunks[0]);

    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title("Progresso"))
        .gauge_style(Style::default().fg(Color::Cyan))
        .ratio(app.progress_ratio)
        .label(app.progress_label.clone());
    f.render_widget(gauge, footer_chunks[1]);
}

fn print_summary(app: &App) {
    println!("Resumo das validações:");
    if app.results.is_empty() {
        println!("(nenhuma validação realizada)");
        return;
    }

    for (path, rec) in &app.results {
        if let Some(err) = &rec.error {
            println!("- ERROR  {}  ({})", path.display(), err);
        } else if rec.ok {
            println!("- FINE   {}", path.display());
        } else {
            println!("- TRASH  {}", path.display());
        }
    }
}


