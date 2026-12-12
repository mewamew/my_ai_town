//! 本机小镇管理服务：页面、小镇列表、按需启动世界进程。只有这一份：安卓、mac、Windows 的应用壳启动它，
//! 电脑上 pnpm dev / preview 也是它（scripts/start-client.mjs）。建镇的生成器在网页里跑，这里校验成品、保存。
mod builtin;
mod creation;
pub mod error;
mod hosts;
pub mod http;
mod positions;
mod routes;
pub mod storage;
mod ws;

use error::ApiError;
use hosts::Hosts;
use rand::RngCore;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use storage::Storage;

pub struct Options {
    /// 用户数据目录：towns/、config/。
    pub root: PathBuf,
    /// 应用自带的数据目录（含 data/ 与 config/）。
    pub app: PathBuf,
    /// 前端构建目录（index.html、game.html、assets/）。
    pub web: PathBuf,
    pub host_bin: PathBuf,
    /// 0 表示随机端口；非 0 时被占用就往后找 10 个。
    pub port: u16,
    pub ready_file: Option<PathBuf>,
    /// 设了口令时，接口只认带会话 Cookie 的请求（同机其他应用也能连 127.0.0.1）。
    pub session_secret: Option<String>,
    pub max_running: usize,
    pub mock_llm: bool,
    pub stop_on_stdin_close: bool,
}

const USAGE: &str = "town-manager --root <数据目录> --app <应用数据目录> --web <前端构建目录> \
--host-bin <host> [--port 0] [--ready-file 路径] [--session-secret 口令] [--max-running 1] \
[--mock-llm] [--stop-on-stdin-close]";

impl Options {
    pub fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut values: HashMap<String, String> = HashMap::new();
        let mut flags = Vec::new();
        let mut it = args;
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--mock-llm" | "--stop-on-stdin-close" => flags.push(arg),
                "--root" | "--app" | "--web" | "--host-bin" | "--port" | "--ready-file"
                | "--session-secret" | "--max-running" => {
                    let value = it.next().ok_or_else(|| format!("{arg} 缺少参数值"))?;
                    values.insert(arg, value);
                }
                other => return Err(format!("未知参数 {other}\n{USAGE}")),
            }
        }
        // 世界进程的工作目录与本进程不同，相对路径一律先转成绝对路径。
        let path = |key: &str| {
            let value = values
                .get(key)
                .map(PathBuf::from)
                .ok_or_else(|| format!("缺少 {key}\n{USAGE}"))?;
            Ok::<_, String>(std::path::absolute(&value).unwrap_or(value))
        };
        let number = |key: &str, default: usize| -> Result<usize, String> {
            values.get(key).map_or(Ok(default), |v| {
                v.parse().map_err(|_| format!("{key} 的值无效：{v}"))
            })
        };
        Ok(Self {
            root: path("--root")?,
            app: path("--app")?,
            web: path("--web")?,
            host_bin: path("--host-bin")?,
            port: u16::try_from(number("--port", 0)?)
                .map_err(|_| "--port 必须在 0 到 65535 之间")?,
            ready_file: values
                .get("--ready-file")
                .map(|p| std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p))),
            session_secret: values.get("--session-secret").cloned(),
            // 同时只运行一个小镇：退出就保存关闭，进另一个小镇时先关掉还开着的那个
            max_running: number("--max-running", 1)?.max(1),
            mock_llm: flags.iter().any(|f| f == "--mock-llm"),
            stop_on_stdin_close: flags.iter().any(|f| f == "--stop-on-stdin-close"),
        })
    }
}

pub struct App {
    pub options: Options,
    storage: Storage,
    hosts: Hosts,
    town_locks: TownLocks,
    /// 用户目录里的应用配置（模型服务、密钥、道具库路径），建镇时读
    config: std::path::PathBuf,
    drafts: creation::Drafts,
    /// 内置模型的下载线程
    downloads: builtin::Downloads,
    /// 打开小镇一个接一个地办，见 opening()
    opening: Mutex<()>,
}

impl App {
    fn stopping(&self) -> bool {
        host::process::stopping()
    }

    /// 要进的小镇没在运行、而同时运行的小镇已经跑满：先保存并关掉最久没人进过的，腾出位置。
    /// 手机上只跑一个小镇，进另一个就等于换过去，不用玩家自己去关。
    fn make_room(&self, id: &str, automatic: bool) -> Result<(), ApiError> {
        while !self.hosts.is_running(id) && self.hosts.full() {
            let Some(oldest) = self.hosts.least_recent(id) else {
                break;
            };
            let _serial = self.town_lock(&oldest);
            if !self.hosts.is_running(&oldest) {
                continue;
            }
            // A → B → C 后，A 断线重连时 B 已经不在。只许手动进镇腾位置。
            if automatic {
                let name = self.storage.name(&oldest);
                return Err(ApiError::new(
                    409,
                    format!("另一个页面打开了「{name}」，已达到同时运行的小镇上限"),
                ));
            }
            self.hosts.close(&oldest)?;
        }
        Ok(())
    }

    /// 打开小镇一个接一个地办，查名额、腾位置、启动世界连成一步，办完（成功或失败）才轮到下一个。
    /// 世界启动要好几秒，这段时间里它还不算在运行：两个小镇同时打开时，要是各办各的，两边都以为
    /// 还有空位，就会超过同时运行的上限。同一个小镇的开关另有 town_lock。
    fn opening(&self) -> MutexGuard<'_, ()> {
        // 守着的没有数据，前一个请求中途出错退出也不影响后面的
        self.opening.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 同一个小镇的开关、删除与道具摆放串行执行。
    fn town_lock(&self, id: &str) -> TownGuard<'_> {
        let mut busy = self.town_locks.busy.lock().unwrap();
        while busy.contains(id) {
            busy = self.town_locks.freed.wait(busy).unwrap();
        }
        busy.insert(id.to_owned());
        TownGuard {
            locks: &self.town_locks,
            id: id.to_owned(),
        }
    }
}

#[derive(Default)]
struct TownLocks {
    busy: Mutex<HashSet<String>>,
    freed: Condvar,
}

struct TownGuard<'a> {
    locks: &'a TownLocks,
    id: String,
}

impl Drop for TownGuard<'_> {
    fn drop(&mut self) {
        self.locks.busy.lock().unwrap().remove(&self.id);
        self.locks.freed.notify_all();
    }
}

/// 32 位十六进制随机串：连接口令、临时目录名。
pub fn token() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 一个数据目录只允许一个管理服务；上一个进程已退出时接管它留下的锁。锁里记着进程号和用的是哪份应用数据
/// （电脑上是仓库目录）：Windows 本地启动器据此认出 5174 上的服务用的是不是这份源码和这个数据目录。
struct ManagerLock {
    _guard: std::fs::File,
    dir: PathBuf,
}

impl Drop for ManagerLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.dir.join("owner.json"));
        let _ = std::fs::remove_dir(&self.dir);
    }
}

fn acquire_lock(root: &std::path::Path, app: &std::path::Path) -> Result<ManagerLock, ApiError> {
    let lock = root.join("manager.lock");
    std::fs::create_dir_all(root)?;
    // 创建目录和写 owner.json 之间有空档。先锁住固定文件，再检查旧版留下的进程号。
    let guard = host::process::exclusive_lock(&root.join("manager.guard"), false)
        .map_err(|e| ApiError::bad(format!("无法独占数据目录，请先关闭其他小镇管理服务：{e}")))?;
    if let Err(e) = std::fs::create_dir(&lock) {
        if e.kind() != std::io::ErrorKind::AlreadyExists
            || !std::fs::symlink_metadata(&lock)?.is_dir()
        {
            return Err(e.into());
        }
        let owner = storage::read_json(&lock.join("owner.json")).ok();
        let pid = owner
            .filter(|o| o["guarded"] != true)
            .and_then(|o| o["pid"].as_u64());
        let running = pid
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(host::process::still_running);
        if running {
            return Err(ApiError::bad("此数据目录已有小镇管理服务，请先关闭该服务"));
        }
    }
    storage::write_json(
        &lock.join("owner.json"),
        &json!({ "pid": std::process::id(), "source": app.to_string_lossy(), "guarded": true }),
    )?;
    Ok(ManagerLock {
        _guard: guard,
        dir: lock,
    })
}

fn bind(port: u16) -> Result<TcpListener, String> {
    let tries = if port == 0 { 1 } else { 10 };
    let mut last = String::new();
    for offset in 0..tries {
        match TcpListener::bind(("127.0.0.1", port.saturating_add(offset))) {
            Ok(listener) => return Ok(listener),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("无法监听本机端口 {port}：{last}"))
}

pub fn run(options: Options) -> Result<(), String> {
    let _lock = acquire_lock(&options.root, &options.app).map_err(|e| e.message)?;
    let storage = Storage::new(options.root.clone(), options.app.clone());
    storage.init().map_err(|e| e.message)?;
    serve(options, storage)
}

// 有连接就马上处理，空闲时每 100 毫秒检查一次退出标记。固定睡眠会让页面上
// 每个串行请求都多等一轮，尤其是分批加载的小文件和进度查询。
fn wait_for_client(listener: &TcpListener) {
    #[cfg(unix)]
    let result = {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: listener 和唯一的 pollfd 在调用期间都有效。
        unsafe { libc::poll(&mut fd, 1, 100) }
    };
    #[cfg(windows)]
    let result = {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{WSAPoll, POLLRDNORM, WSAPOLLFD};
        let mut fd = WSAPOLLFD {
            fd: listener.as_raw_socket() as _,
            events: POLLRDNORM,
            revents: 0,
        };
        // SAFETY: listener 和唯一的 WSAPOLLFD 在调用期间都有效。
        unsafe { WSAPoll(&mut fd, 1, 100) }
    };
    #[cfg(not(any(unix, windows)))]
    let result = -1;
    if result < 0 {
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn serve(options: Options, storage: Storage) -> Result<(), String> {
    let config = storage::setup_config(&options.root, &options.app).map_err(|e| e.message)?;
    let hosts = Hosts::new(
        options.host_bin.clone(),
        options.app.clone(),
        config.clone(),
        options.max_running,
        options.mock_llm,
    );
    let listener = bind(options.port)?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    if let Some(ready) = &options.ready_file {
        let ready_json = json!({ "pid": std::process::id(), "port": port });
        host::persistence::atomic_write(ready, ready_json.to_string().as_bytes())
            .map_err(|e| e.to_string())?;
    }
    println!(
        "[town-manager] http://127.0.0.1:{port} · {}",
        options.root.display()
    );
    let app = Arc::new(App {
        options,
        storage,
        hosts,
        town_locks: TownLocks::default(),
        config,
        drafts: creation::Drafts::default(),
        downloads: builtin::Downloads::default(),
        opening: Mutex::new(()),
    });
    while !host::process::stopping() {
        match listener.accept() {
            Ok((stream, _)) => {
                let app = app.clone();
                std::thread::spawn(move || connection(&app, stream));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                wait_for_client(&listener);
            }
            Err(e) => {
                eprintln!("[town-manager] {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    // 等已经开始的开镇完成登记；否则退出清单可能漏掉仍在启动的 host。锁顺序与 open 相同。
    let _opening = app.opening();
    let mut failed = Vec::new();
    for id in app.hosts.ids() {
        let _serial = app.town_lock(&id);
        if let Err(e) = app.hosts.close(&id) {
            failed.push(e.message);
        }
    }
    if failed.is_empty() {
        println!("[town-manager] 已保存并退出");
        Ok(())
    } else {
        Err(failed.join("；"))
    }
}

fn connection(app: &App, mut stream: TcpStream) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let request = match http::read_request(&mut stream) {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(e) => {
            let status = if e.kind() == std::io::ErrorKind::FileTooLarge {
                413
            } else {
                400
            };
            let error = ApiError::new(status, e.to_string());
            let _ = http::write_response(
                &mut stream,
                &http::Response::json(status, &error.body()),
                false,
            );
            return;
        }
    };
    let response = routes::handle(app, &request);
    let _ = http::write_response(&mut stream, &response, request.method == "HEAD");
}
