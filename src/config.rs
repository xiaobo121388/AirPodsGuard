use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 自动关闭 AirPods 麦克风 (核心功能)
    pub auto_disable_mic: bool,
    /// 同时关闭 AirPods Hands-Free (免提) 播放设备
    pub disable_handsfree_render: bool,
    /// 当无法彻底禁用时(或禁用前)，自动将默认麦克风切换为非蓝牙麦克风
    pub auto_switch_default_mic: bool,
    /// 同时尝试在蓝牙层禁用 Hands-Free Telephony (HFP) 服务 (需管理员权限)
    pub auto_disable_bt_hfp: bool,
    /// 开启音频低延迟模式 (IAudioClient3 最小周期 + 静音流保持唤醒)
    pub low_audio_latency: bool,
    /// 低延迟模式作用范围: "airpods_only" 或 "default_output"
    pub low_latency_scope: String,
    /// 自动关闭 Windows 通话自动降音 (UserDuckingPreference = 3)
    pub disable_audio_ducking: bool,
    /// 开机自启动
    pub auto_start: bool,
    /// 启动时最小化到系统托盘
    pub start_minimized: bool,
    /// 关闭窗口时最小化到系统托盘而不是退出
    pub close_to_tray: bool,
    /// 匹配的设备关键字 (逗号分隔，默认 "AirPods")
    pub target_keywords: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            auto_disable_mic: true,
            disable_handsfree_render: true,
            auto_switch_default_mic: true,
            auto_disable_bt_hfp: false,
            low_audio_latency: true,
            low_latency_scope: "airpods_only".to_string(),
            disable_audio_ducking: true,
            auto_start: false,
            start_minimized: false,
            close_to_tray: true,
            target_keywords: vec!["AirPods".to_string()],
        }
    }
}

impl AppConfig {
    pub fn config_dir() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("AirPodsGuard")
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(cfg) = serde_json::from_str::<AppConfig>(&content) {
                return cfg;
            }
        }
        let cfg = Self::default();
        let _ = cfg.save();
        cfg
    }

    pub fn save(&self) -> Result<(), String> {
        let dir = Self::config_dir();
        fs::create_dir_all(&dir).map_err(|e| format!("创建配置目录失败: {e}"))?;
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("序列化配置失败: {e}"))?;
        fs::write(Self::config_path(), json).map_err(|e| format!("保存配置失败: {e}"))
    }

    pub fn matches_target(&self, name: &str) -> bool {
        let lower = name.to_lowercase();
        self.target_keywords
            .iter()
            .filter(|k| !k.trim().is_empty())
            .any(|kw| lower.contains(&kw.trim().to_lowercase()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub time: String,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct EventLog {
    entries: VecDeque<LogEntry>,
}

impl EventLog {
    pub fn push(&mut self, level: &str, message: impl Into<String>) {
        let entry = LogEntry {
            time: Local::now().format("%H:%M:%S").to_string(),
            level: level.to_string(),
            message: message.into(),
        };
        if self.entries.len() >= 120 {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    pub fn snapshot(&self) -> Vec<LogEntry> {
        self.entries.iter().rev().cloned().collect()
    }
}
