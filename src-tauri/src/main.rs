// окно у приложения своё, консольное открываться не должно
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Оболочка приложения: тонкая прослойка между интерфейсом и движком.
//!
//! Здесь нет ни логики подписки, ни работы с сетью — всё это в `dp-engine`,
//! который проверяется тестами отдельно. Оболочка отвечает за три вещи:
//! отдать интерфейсу команды, увести долгую работу с потока окна и выполнить
//! сетевые запросы, которым мешало бы правило одного источника.
//!
//! Отличие от Windows-версии одно: там приложение перезапускало себя от
//! администратора целиком, здесь права спрашивает движок через polkit ровно
//! на те команды, которым они нужны. Поэтому команды перезапуска нет.

mod subscription_cache;
mod update;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use dp_engine::{Mode, Server, State, Vpn};
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager, State as TauriState, WindowEvent};

struct App {
    vpn: Arc<Mutex<Vpn>>,
    servers: Mutex<ServerList>,
    /// Нужен при выходе: по этим путям добиваем свои процессы.
    core_dir: PathBuf,
    /// Сюда временное ядро для замера задержки кладёт свой конфиг.
    data_dir: PathBuf,
}

/// Выход уже начат. Флаг разрывает круг: `exit` закрывает окно, окно снова
/// присылает «просят закрыть», а тот обработчик закрытие отменяет.
static QUITTING: AtomicBool = AtomicBool::new(false);

#[derive(Serialize)]
struct ServerView {
    key: String,
    index: usize,
    name: String,
    /// Части подписи: протокол, шифрование, транспорт. Интерфейс рисует
    /// каждую своей меткой, поэтому отдаём списком, а не склеенной строкой.
    transport: Vec<String>,
    /// Подпись узла из панели Remnawave, если она там задана.
    description: Option<String>,
}

#[derive(Serialize)]
struct Status {
    state: State,
    mode: Mode,
    /// Есть ли чем спросить права. Без polkit режим «весь трафик» невозможен,
    /// и честнее сказать это заранее, чем отказать в момент подключения.
    can_elevate: bool,
}

/// Сколько прошло через подключение, байты.
#[derive(Serialize)]
struct Traffic {
    up: u64,
    down: u64,
}

#[derive(Deserialize)]
struct Request {
    method: String,
    url: String,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    body: Option<String>,
    /// Свой таймаут для быстрых проверок доступности; по умолчанию 30 секунд.
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Serialize)]
struct Response {
    status: u16,
    body: String,
}

#[derive(Serialize)]
struct SubscriptionView {
    revision: u64,
    servers: Vec<ServerView>,
    cached: bool,
    saved_at: u64,
}

fn subscription_cache_path(app_handle: &tauri::AppHandle) -> Option<PathBuf> {
    use tauri::Manager;
    Some(app_handle.path().app_data_dir().ok()?.join("subscription-cache.json"))
}

#[derive(Default)]
struct ServerList {
    request: u64,
    revision: u64,
    source: Option<(String, String)>,
    items: Vec<Server>,
}

#[tauri::command]
fn clear_subscription(app: TauriState<'_, App>, app_handle: tauri::AppHandle) -> Result<(), String> {
    let mut list = app.servers.lock().unwrap();
    list.request += 1;
    list.revision += 1;
    list.items.clear();
    list.source = None;
    if let Some(path) = subscription_cache_path(&app_handle) {
        if let Err(error) = std::fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err("Не удалось удалить копию подписки".into());
            }
        }
    }
    Ok(())
}

impl ServerList {
    // Обновление того же списка не должно блокировать connect, пока идёт HTTP.
    fn begin(&mut self, owner: &str, url: &str) -> u64 {
        self.request += 1;
        if !matches!(&self.source, Some((o, u)) if o == owner && u == url) {
            self.revision += 1;
            self.items.clear();
            self.source = Some((owner.into(), url.into()));
        }
        self.request
    }

    fn install(&mut self, servers: Vec<Server>, saved_at: u64, cached: bool) -> SubscriptionView {
        let view = servers
            .iter()
            .enumerate()
            .map(|(index, server)| ServerView {
                key: serde_json::json!([server.name, server.address, server.port, server.network,
                    server.protocol, server.security]).to_string(),
                index,
                name: server.name.clone(),
                transport: server.transport_parts(),
                description: server.description.clone(),
            })
            .collect();
        self.revision += 1;
        self.items = servers;
        SubscriptionView { servers: view, cached, saved_at, revision: self.revision }
    }

    fn restore(&mut self, path: Option<&std::path::Path>, owner: &str, url: &str) -> Option<SubscriptionView> {
        let copy = subscription_cache::get(path?, owner, url)?;
        let servers = dp_engine::subscription::parse(&copy.body);
        if servers.is_empty() {
            return None;
        }
        Some(self.install(servers, copy.saved_at, true))
    }
}

#[cfg(test)]
#[test]
fn restored_servers_stay_connectable_during_refresh() {
    let path = std::env::temp_dir().join(format!(
        "dp-restore-{}-{}", std::process::id(), subscription_cache::now()
    ));
    let copy = subscription_cache::Entry {
        owner: "account".into(),
        url: "one".into(),
        body: r#"[{"remarks":"Local","outbounds":[{"protocol":"vless","settings":{"vnext":[{"address":"demo.invalid","port":443}]}}]}]"#.into(),
        saved_at: 42,
    };
    subscription_cache::update(&path, "account", "one", Some(copy)).unwrap();
    let mut list = ServerList::default();
    list.begin("account", "one");
    let view = list.restore(Some(&path), "account", "one").unwrap();
    assert!(view.cached);
    assert_eq!(view.saved_at, 42);
    let request = list.begin("account", "one");
    assert_eq!(list.revision, view.revision);
    assert_eq!(list.items[0].address, "demo.invalid");
    assert_ne!(list.begin("account", "two"), request);
    assert_ne!(list.revision, view.revision);
    assert!(list.items.is_empty());
    assert!(list.restore(Some(&path), "account", "two").is_none());
    std::fs::remove_file(path).unwrap();
}

/// Только диск. Сразу устанавливаем профили и в движке, чтобы работало подключение.
#[tauri::command]
async fn restore_subscription(
    owner: String,
    url: String,
    app: TauriState<'_, App>,
    app_handle: tauri::AppHandle,
) -> Result<Option<SubscriptionView>, String> {
    let path = subscription_cache_path(&app_handle);
    let mut list = app.servers.lock().unwrap();
    list.begin(&owner, &url);
    Ok(list.restore(path.as_deref(), &owner, &url))
}

enum LoadError {
    Temporary(String),
    Denied(String),
}

#[tauri::command]
async fn load_subscription(
    owner: String,
    url: String,
    hwid: String,
    app: TauriState<'_, App>,
    app_handle: tauri::AppHandle,
) -> Result<SubscriptionView, String> {
    let request = app.servers.lock().unwrap().begin(&owner, &url);
    let cache = subscription_cache_path(&app_handle);
    let fresh = fetch_subscription(&url, &hwid).await.and_then(|body| {
        let servers = dp_engine::subscription::parse(&body);
        if servers.is_empty() {
            Err(LoadError::Temporary("подписка пуста или в незнакомом формате".into()))
        } else {
            Ok((body, servers))
        }
    });
    let mut list = app.servers.lock().unwrap();
    if request != list.request {
        return Err("Загрузка отменена".into());
    }
    let save = |entry| {
        if let Some(path) = &cache {
            if subscription_cache::update(path, &owner, &url, entry).is_err() {
                dp_engine::sys::log("Не удалось обновить сохранённую подписку");
            }
        }
    };
    match fresh {
        Ok((body, servers)) => {
            let saved_at = subscription_cache::now();
            save(Some(subscription_cache::Entry {
                owner: owner.clone(), url: url.clone(), body, saved_at,
            }));
            Ok(list.install(servers, saved_at, false))
        }
        Err(LoadError::Denied(error)) => {
            list.revision += 1;
            list.items.clear();
            save(None);
            Err(error)
        }
        Err(LoadError::Temporary(error)) => {
            list.restore(cache.as_deref(), &owner, &url).ok_or(error)
        }
    }
}

/// Подключение. Работа долгая и блокирующая — уводим её с потока окна,
/// иначе интерфейс перестанет перерисовываться.
#[tauri::command]
async fn connect(index: usize, revision: u64, tun: bool, app: TauriState<'_, App>) -> Result<(), String> {
    let (server, bypass) = {
        let list = app.servers.lock().unwrap();
        if list.revision != revision {
            return Err("Список серверов изменился. Выберите сервер заново.".into());
        }
        let server = list.items.get(index).cloned().ok_or("сервер не выбран")?;
        let bypass = list.items.iter()
            .flat_map(|item| std::iter::once(item.address.clone()).chain(item.addresses.iter().cloned()))
            .filter(|address| !address.is_empty())
            .collect::<Vec<_>>();
        (server, bypass)
    };
    let mode = if tun { Mode::Tun } else { Mode::Proxy };
    let vpn = Arc::clone(&app.vpn);
    match tauri::async_runtime::spawn_blocking(move || {
        let mut vpn = vpn.lock().unwrap();
        vpn.set_bypass(bypass);
        vpn.connect(&server, mode)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(error.to_string()),
    }
}

/// Ходит ли трафик через подключение. Замок движка держим только на миг —
/// узнать порт: сама проверка длится секунды, и всё это время окно не
/// должно ждать ответа на «статус».
#[tauri::command]
async fn probe(app: TauriState<'_, App>) -> Result<bool, String> {
    let Some(port) = app.vpn.lock().unwrap().http_port() else {
        return Ok(false);
    };
    tauri::async_runtime::spawn_blocking(move || dp_engine::probe(port))
        .await
        .map_err(|error| error.to_string())
}

/// Счётчики «получено / отправлено». Замок движка — только узнать порт:
/// сам запрос к ядру идёт уже без него.
#[tauri::command]
async fn traffic(app: TauriState<'_, App>) -> Result<Option<Traffic>, String> {
    let Some((core, port)) = app.vpn.lock().unwrap().stats_endpoint() else {
        return Ok(None);
    };
    tauri::async_runtime::spawn_blocking(move || {
        dp_engine::traffic(&core, port).map(|(up, down)| Traffic { up, down })
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
async fn disconnect(app: TauriState<'_, App>) -> Result<(), String> {
    let vpn = Arc::clone(&app.vpn);
    tauri::async_runtime::spawn_blocking(move || vpn.lock().unwrap().disconnect())
        .await
        .map_err(|error| error.to_string())
}

/// Сколько ждём узел. Больше двух секунд ждать бессмысленно: такой узел
/// всё равно непригоден, а список должен обновиться быстро.
const PING_TIMEOUT: Duration = Duration::from_millis(2000);

/// Сколько узлов щупаем разом. По одному список из двадцати серверов
/// обновлялся бы полминуты, а все сразу — это два десятка одновременных
/// соединений с одного адреса, что на стороне панели выглядит как перебор.
const PING_BATCH: usize = 4;

/// Время установки TCP-соединения с узлом, в миллисекундах. -1 — не ответил.
///
/// Это не ICMP: до серверов панели он обычно не доходит, его режут по
/// дороге. Здесь то же соединение, которым потом пойдёт трафик, поэтому
/// цифра отвечает на вопрос «через какой узел будет быстрее», а не на
/// вопрос «доходит ли пакет».
///
/// Разрешение имени в замер не входит: оно кешируется системой, и первый
/// узел иначе выглядел бы вдвое хуже остальных на ровном месте.
fn measure(address: &str, port: u16) -> i64 {
    let resolved: Vec<SocketAddr> = match (address, port).to_socket_addrs() {
        Ok(list) => list.collect(),
        Err(_) => return -1,
    };
    for addr in resolved {
        let start = Instant::now();
        if TcpStream::connect_timeout(&addr, PING_TIMEOUT).is_ok() {
            return start.elapsed().as_millis() as i64;
        }
    }
    -1
}

/// Задержка до всех узлов подписки, в порядке списка.
///
/// Узлы поверх UDP (Hysteria2 и подобные) TCP-соединение не принимают —
/// их меряем через само ядро, см. `dp_engine::real_delay`.
#[tauri::command]
async fn ping_servers(app: TauriState<'_, App>) -> Result<Vec<i64>, String> {
    let targets: Vec<Server> = app.servers.lock().unwrap().items.clone();
    let core_dir = app.core_dir.clone();
    let work_dir = app.data_dir.join("ping");

    // Замер блокирующий, поэтому уводим его с потока окна целиком: иначе
    // на время проверки интерфейс перестанет отвечать.
    tauri::async_runtime::spawn_blocking(move || {
        let mut results = Vec::with_capacity(targets.len());
        for batch in targets.chunks(PING_BATCH) {
            let measured: Vec<i64> = std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|server| {
                        let (core_dir, work_dir) = (&core_dir, &work_dir);
                        scope.spawn(move || {
                            if dp_engine::over_udp(server) {
                                dp_engine::real_delay(core_dir, work_dir, server)
                            } else {
                                measure(&server.address, server.port)
                            }
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap_or(-1))
                    .collect()
            });
            results.extend(measured);
        }
        results
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
fn status(app: TauriState<'_, App>) -> Status {
    let vpn = app.vpn.lock().unwrap();
    Status {
        state: vpn.state(),
        mode: vpn.mode(),
        can_elevate: dp_engine::tun::has_pkexec(),
    }
}

/// Где лежат ядро и мост.
///
/// Одного ответа тут нет: приложение живёт то распакованным рядом с собой,
/// то установленным пакетом, то внутри AppImage. Поэтому проверяем все
/// привычные места по очереди и берём первое, где ядро действительно есть.
/// Если не нашли — возвращаем самый вероятный путь: движок скажет о пропаже
/// понятнее, чем пустая папка.
fn find_core_dir(resources: Option<PathBuf>) -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = resources {
        candidates.push(dir.join("core"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("core"));
        }
    }
    candidates.push(PathBuf::from("/usr/lib/darkprince-vpn/core"));

    for candidate in &candidates {
        if candidate.join("xray").exists() {
            return candidate.clone();
        }
    }
    candidates.into_iter().next().unwrap_or_else(|| PathBuf::from("core"))
}

fn show_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Полный выход по кнопке из окна.
#[tauri::command]
fn quit_app(app_handle: tauri::AppHandle) {
    quit(&app_handle);
}

/// Запущено ли приложение системой при входе, а не человеком.
///
/// Окно при таком запуске не показываем — приложение уходит в трей.
fn started_by_system() -> bool {
    std::env::args().any(|arg| arg == "--autostart")
}

#[tauri::command]
fn autostart_enabled(app_handle: tauri::AppHandle) -> bool {
    use tauri_plugin_autostart::ManagerExt;
    app_handle.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
fn set_autostart(app_handle: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let launcher = app_handle.autolaunch();
    if enabled {
        launcher.enable().map_err(|e| e.to_string())
    } else {
        launcher.disable().map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn open_url(url: String) {
    // ссылку открываем в браузере по умолчанию
    dp_engine::sys::command("xdg-open").arg(&url).spawn().ok();
}

/// Запрос в кабинет. Идёт из Rust, а не из страницы: у окна свой источник,
/// и браузерное правило одного источника не пустило бы его наружу.
#[tauri::command]
async fn http(request: Request) -> Result<Response, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;

    let method = reqwest::Method::from_bytes(request.method.to_uppercase().as_bytes())
        .map_err(|_| "неизвестный метод запроса".to_string())?;
    let mut builder = client.request(method, &request.url);
    if let Some(ms) = request.timeout_ms {
        builder = builder.timeout(std::time::Duration::from_millis(ms));
    }
    for (name, value) in request.headers {
        builder = builder.header(name, value);
    }
    if let Some(body) = request.body {
        builder = builder.body(body);
    }

    let response = builder
        .send()
        .await
        .map_err(|_| "нет соединения с сервером. Проверьте интернет.".to_string())?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    Ok(Response { status, body })
}

/// Скачивание подписки. Заголовки здесь не украшение:
///
/// * панель отдаёт формат по клиенту — без `User-Agent` известного клиента
///   вместо конфига Xray приходит совсем другое, и разбирать нечего;
/// * по `x-hwid` и соседям панель ведёт учёт устройств. Без них компьютер не
///   появится в списке устройств кабинета, а лимит тарифа не сработает.
async fn fetch_subscription(url: &str, hwid: &str) -> Result<String, LoadError> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), "v2rayNG/1.10.7".to_string());
    headers.insert("Accept".to_string(), "text/plain".to_string());
    headers.insert("x-hwid".to_string(), hwid.to_string());
    headers.insert("x-device-os".to_string(), "Linux".to_string());
    headers.insert("x-ver-os".to_string(), os_version());
    headers.insert("x-device-model".to_string(), machine_name());

    let response = http(Request {
        method: "GET".into(),
        url: url.to_string(),
        headers,
        body: None,
        timeout_ms: None,
    })
    .await.map_err(LoadError::Temporary)?;
    if !(200..300).contains(&response.status) {
        let error = format!("сервер подписки ответил {}", response.status);
        return Err(match response.status {
            401 | 403 | 404 | 410 => LoadError::Denied(error),
            _ => LoadError::Temporary(error),
        });
    }
    Ok(response.body)
}

fn machine_name() -> String {
    dp_engine::sys::text("hostname", &[]).unwrap_or_else(|| "Linux PC".to_string())
}

/// Название дистрибутива. Спрашивается один раз за запуск: ответ не меняется.
fn os_version() -> String {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION
        .get_or_init(|| {
            std::fs::read_to_string("/etc/os-release")
                .ok()
                .and_then(|text| {
                    text.lines()
                        .find(|line| line.starts_with("PRETTY_NAME="))
                        .map(|line| line.trim_start_matches("PRETTY_NAME=").trim_matches('"').to_string())
                })
                .unwrap_or_else(|| "Linux".to_string())
        })
        .clone()
}

/// Полный выход: снять соединение, вернуть системный прокси, убить свои
/// процессы и освободить порты — и только потом закрыться.
///
/// Всё это делается на отдельном потоке. На потоке окна нельзя: разбор
/// туннеля ходит в `ip` и может спросить пароль, а пока поток окна занят,
/// приложение выглядит зависшим.
fn quit(app: &tauri::AppHandle) {
    // второе нажатие «Выход», пока идёт первое, ничего не меняет
    if QUITTING.swap(true, Ordering::SeqCst) {
        return;
    }

    let handle = app.clone();
    let core_dir = app
        .try_state::<App>()
        .map(|state| state.core_dir.clone())
        .unwrap_or_default();

    // Страховка на случай, если замок занят долгим подключением: выйти
    // приложение обязано в любом случае, иначе значок останется висеть.
    let failsafe = core_dir.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(30));
        dp_engine::sys::log("выход затянулся — закрываемся принудительно");
        Vpn::clear_stale_state(&failsafe);
        std::process::exit(0);
    });

    std::thread::spawn(move || {
        if let Some(state) = handle.try_state::<App>() {
            if let Ok(mut vpn) = state.vpn.lock() {
                vpn.disconnect();
            }
        }
        Vpn::clear_stale_state(&core_dir);
        dp_engine::sys::log("--- выход ---");
        handle.exit(0);
    });
}

/// Пока поднят туннель, раз в пять секунд сверяем, через какой интерфейс
/// система выходит в сеть: сменился — ядро перезапускается с привязкой к
/// новому. Спрашиваем без замка движка, а замок берём, только если он
/// свободен: идёт подключение — проверим в следующий раз.
fn watch_network(vpn: Arc<Mutex<Vpn>>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(5));
        let up = vpn.try_lock().map(|vpn| vpn.tunnel_up()).unwrap_or(false);
        if !up {
            continue;
        }
        let interface = dp_engine::tun::default_route().map(|route| route.dev);
        if let Ok(mut vpn) = vpn.try_lock() {
            vpn.follow_route(interface);
        }
    });
}

fn main() {
    tauri::Builder::default()
        // Второй запуск не поднимает второе приложение, а показывает уже
        // работающее. Без этого каждый повторный запуск вешал в трей ещё
        // один значок: приложение живёт с закрытым окном, ярлык об этом не
        // знает, и значки копились по числу запусков.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_window(app);
        }))
        // Автозапуск. Аргумент --autostart отличает запуск системой от
        // запуска руками: в первом случае окно не показываем, приложение
        // живёт в трее — иначе каждое включение компьютера начиналось бы с
        // окна поверх рабочего стола.
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        // Обновления. Ставить их сами мы можем только у AppImage — почему,
        // написано в update.rs; проверять новую версию не мешает никому.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let core_dir = find_core_dir(app.path().resource_dir().ok());
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| PathBuf::from("."));

            std::fs::create_dir_all(&data_dir).ok();
            dp_engine::sys::set_log_path(data_dir.join("app.log"));
            dp_engine::sys::log(&format!(
                "--- запуск {} ---\nядро ищем в {}",
                env!("CARGO_PKG_VERSION"),
                core_dir.display()
            ));

            // Окно объявлено скрытым, поэтому показываем его сами — но
            // только если запустил человек. При запуске системой приложение
            // поднимается сразу в трей: окно поверх рабочего стола на каждом
            // включении компьютера никому не нужно.
            if !started_by_system() {
                show_window(app.handle());
            }

            // следы прошлого запуска, если его завершили жёстко
            Vpn::clear_stale_state(&core_dir);

            let vpn = Arc::new(Mutex::new(Vpn::new(core_dir.clone(), data_dir.clone())));
            watch_network(Arc::clone(&vpn));
            app.manage(App {
                vpn,
                servers: Mutex::new(ServerList::default()),
                core_dir,
                data_dir,
            });

            // Значок в трее. Приложение продолжает работать с закрытым
            // окном: соединение живёт, пока его не выключат явно.
            let open = MenuItem::with_id(app, "open", "Открыть", true, None::<&str>)?;
            let connect = MenuItem::with_id(app, "connect", "Подключиться", true, None::<&str>)?;
            let disconnect =
                MenuItem::with_id(app, "disconnect", "Отключиться", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &connect, &disconnect, &quit_item])?;

            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().unwrap())
                .tooltip("DPrince")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show_window(app),
                    // подключением занимается страница: она знает выбранный
                    // сервер и режим, и делает это тем же путём, что и кнопка
                    "connect" => {
                        let _ = app.emit("tray", "connect");
                    }
                    "disconnect" => {
                        let _ = app.emit("tray", "disconnect");
                    }
                    "quit" => quit(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::Click { button, .. } = event {
                        if button == tauri::tray::MouseButton::Left {
                            show_window(tray.app_handle());
                        }
                    }
                })
                .build(app)?;

            // Крестик сам по себе ничего не решает: закрыть окно и закрыть
            // приложение — разные вещи, а соединение переживает закрытое
            // окно. Спрашивает страница — своим окном, а не системным.
            if let Some(window) = app.get_webview_window("main") {
                let handle = window.clone();
                window.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        if QUITTING.load(Ordering::SeqCst) {
                            return; // выход уже идёт — не мешаем
                        }
                        api.prevent_close();
                        let _ = handle.show();
                        let _ = handle.unminimize();
                        let _ = handle.set_focus();
                        let _ = handle.emit("close-requested", ());
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            restore_subscription,
            load_subscription,
            clear_subscription,
            connect,
            probe,
            disconnect,
            status,
            ping_servers,
            traffic,
            autostart_enabled,
            set_autostart,
            open_url,
            quit_app,
            http,
            update::check_update,
            update::install_update
        ])
        .run(tauri::generate_context!())
        .expect("не удалось запустить приложение");
}
