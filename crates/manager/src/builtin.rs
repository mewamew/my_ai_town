//! 一次只运行一个下载线程。玩家换了目标或重试时，上一轮可能正在等网络、校验或退出。
//! 保留一次唤醒，线程结束前重新读取最新意图。下载本身在 host::builtin_store。
use crate::creation::load_app;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Running,
    Pending,
}

#[derive(Default)]
pub struct Downloads {
    state: Arc<Mutex<State>>,
}

impl Downloads {
    pub fn ensure(&self, config: &Path) {
        let mut state = self.state.lock().unwrap();
        if !matches!(*state, State::Idle) {
            *state = State::Pending;
            return;
        }
        *state = State::Running;
        let worker = self.state.clone();
        let config = config.to_owned();
        std::thread::spawn(move || loop {
            match load_app(&config) {
                Ok(app) => host::builtin_store::work(&app),
                Err(e) => eprintln!("[town-manager] 内置模型下载没能开始：{}", e.message),
            }
            let mut state = worker.lock().unwrap();
            if !matches!(*state, State::Pending) {
                *state = State::Idle;
                return;
            }
            *state = State::Running;
        });
    }
}
