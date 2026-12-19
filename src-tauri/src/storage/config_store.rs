// config.json 读写（API 密钥经 DPAPI 加密落盘，仅本机保存，永不入 git）
use std::fs;
use std::path::PathBuf;

use crate::domain::settings::AppSettings;

use super::{dpapi, StoreError};

// 密钥解密失败的警告文案（异机/异账户拷来的配置）
pub const KEY_DECRYPT_WARNING: &str = "密钥无法解密（可能来自其他账户/机器），请重新填写";

// Clone 只为把句柄搬进 spawn_blocking 闭包（#10）；读写实现保持同步不变
#[derive(Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    // 读配置；文件缺失或损坏时回退默认值（警告见 load_with_warning）
    pub fn load(&self) -> AppSettings {
        let (settings, warnings) = self.load_with_warning();
        // 运行期 load 路径不再静默（C4）：损坏备份/坏密文置空也要留痕进日志
        //（警告文案只含备份文件名与提示语，不含 API 密钥）
        for message in &warnings {
            log::warn!("配置加载警告：{message}");
        }
        settings
    }

    // 读配置并返回警告文案列表：配置损坏已备份、密钥无法解密
    pub fn load_with_warning(&self) -> (AppSettings, Vec<String>) {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            // 文件缺失是正常状态（首次运行），不算损坏
            Err(_) => return (AppSettings::default(), Vec::new()),
        };
        let mut value: serde_json::Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => return self.backup_corrupt_file(),
        };
        let mut warnings = Vec::new();
        for field in ["asr", "summarizer"] {
            let Some(key_value) = value
                .get_mut(field)
                .and_then(|section| section.get_mut("api_key"))
            else {
                continue;
            };
            let Some(stored) = key_value.as_str() else {
                continue;
            };
            if !stored.starts_with(dpapi::PREFIX) {
                // 旧版明文配置照常接受，下次 save 自动加密
                continue;
            }
            let stored = stored.to_string();
            match dpapi::open(&stored) {
                Ok(plain) => *key_value = serde_json::Value::String(plain),
                Err(_) => {
                    // 密文损坏或来自其他账户/机器：置空该密钥，不 panic
                    *key_value = serde_json::Value::String(String::new());
                    warnings.push(KEY_DECRYPT_WARNING.to_string());
                }
            }
        }
        match serde_json::from_value::<AppSettings>(value) {
            Ok(settings) => (settings, warnings),
            Err(_) => {
                let (defaults, mut backup_warnings) = self.backup_corrupt_file();
                warnings.append(&mut backup_warnings);
                (defaults, warnings)
            }
        }
    }

    pub fn save(&self, settings: &AppSettings) -> Result<(), StoreError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| StoreError(e.to_string()))?;
        }
        let mut value = serde_json::to_value(settings).map_err(|e| StoreError(e.to_string()))?;
        // 仅加密两个 api_key 字段，其余配置保持明文可读
        for field in ["asr", "summarizer"] {
            let Some(key_value) = value
                .get_mut(field)
                .and_then(|section| section.get_mut("api_key"))
            else {
                continue;
            };
            let Some(plain) = key_value.as_str() else {
                continue;
            };
            if plain.is_empty() || plain.starts_with(dpapi::PREFIX) {
                continue;
            }
            let sealed = dpapi::seal(plain).map_err(StoreError)?;
            *key_value = serde_json::Value::String(sealed);
        }
        let json = serde_json::to_string_pretty(&value).map_err(|e| StoreError(e.to_string()))?;
        fs::write(&self.path, json).map_err(|e| StoreError(e.to_string()))
    }

    // 配置损坏：原文件改名备份（config.json.bak-<yyyyMMddHHmmss>），回退默认值并给出警告
    fn backup_corrupt_file(&self) -> (AppSettings, Vec<String>) {
        let stamp = chrono::Local::now().format("%Y%m%d%H%M%S").to_string();
        let base = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config.json");
        let backup_name = format!("{base}.bak-{stamp}");
        let backup_path = self.path.with_file_name(&backup_name);
        let message = match fs::rename(&self.path, &backup_path) {
            Ok(()) => format!("配置文件已损坏，原文件已备份为 {backup_name}，请重新填写设置"),
            Err(e) => format!("配置文件已损坏，且原文件备份失败（{e}），请重新填写设置"),
        };
        (AppSettings::default(), vec![message])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::settings::{ProviderConfig, ProviderKind};
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ca_config_test_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join("config.json")
    }

    fn mimo_settings() -> AppSettings {
        let mut settings = AppSettings::default();
        settings.asr = ProviderConfig {
            provider: ProviderKind::Mimo,
            api_key: "sk-test-123".to_string(),
            base_url: "https://example.test/v1".to_string(),
            model: "mimo-v2.5-asr".to_string(),
        };
        settings.summarizer.api_key = "sk-test-456".to_string();
        settings
    }

    #[test]
    fn save_then_load_round_trip() {
        let path = temp_path();
        let store = ConfigStore::new(&path);
        let mut settings = AppSettings::default();
        settings.asr = ProviderConfig {
            provider: ProviderKind::Mimo,
            api_key: "sk-test-123".to_string(),
            base_url: "https://example.test/v1".to_string(),
            model: "mimo-v2.5-asr".to_string(),
        };
        store.save(&settings).unwrap();
        let back = store.load();
        assert_eq!(back.asr.api_key, "sk-test-123");
        assert_eq!(back.asr.provider, ProviderKind::Mimo);
        assert_eq!(back.summarizer.model, "mimo-v2.6-flash");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn missing_file_falls_back_to_default() {
        let path = std::env::temp_dir().join("ca_config_missing_nonexistent.json");
        let _ = fs::remove_file(&path);
        let store = ConfigStore::new(&path);
        let (settings, warnings) = store.load_with_warning();
        assert!(warnings.is_empty());
        assert!(settings.asr.api_key.is_empty());
        // 识别默认本地 FunASR，总结默认小米 MiMo
        assert_eq!(settings.asr.provider, crate::domain::settings::ProviderKind::Funasr);
        assert_eq!(settings.asr.base_url, crate::domain::settings::FUNASR_BASE_URL);
        assert_eq!(settings.summarizer.model, "mimo-v2.6-flash");
    }

    // 测试 1：DPAPI 加解密往返（磁盘上不是明文 sk-，load 还原一致）
    #[test]
    fn dpapi_round_trip_hides_plaintext_on_disk() {
        let path = temp_path();
        let store = ConfigStore::new(&path);
        store.save(&mimo_settings()).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("sk-test-123"), "磁盘不应出现明文识别密钥：{raw}");
        assert!(!raw.contains("sk-test-456"), "磁盘不应出现明文总结密钥：{raw}");
        assert!(raw.contains("\"dpapi:"), "密钥应为 dpapi: 前缀密文：{raw}");
        let (back, warnings) = store.load_with_warning();
        assert!(warnings.is_empty());
        assert_eq!(back.asr.api_key, "sk-test-123");
        assert_eq!(back.summarizer.api_key, "sk-test-456");
        let _ = fs::remove_file(&path);
    }

    // 测试 2：旧明文配置迁移（load 正常 → save 后磁盘含 dpapi: 前缀）
    #[test]
    fn legacy_plaintext_config_migrates_on_save() {
        let path = temp_path();
        let json = serde_json::to_string_pretty(&mimo_settings()).unwrap();
        assert!(json.contains("sk-test-123"));
        fs::write(&path, &json).unwrap();
        let store = ConfigStore::new(&path);
        let (back, warnings) = store.load_with_warning();
        assert!(warnings.is_empty());
        assert_eq!(back.asr.api_key, "sk-test-123");
        assert_eq!(back.summarizer.api_key, "sk-test-456");
        store.save(&back).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("sk-test-123"), "save 后不应再有明文：{raw}");
        assert!(raw.contains("\"dpapi:"), "save 后密钥应加密：{raw}");
        let _ = fs::remove_file(&path);
    }

    // 测试 3：坏密文 → 该密钥置空、不 panic、有警告文案（另一密钥不受影响）
    #[test]
    fn bad_ciphertext_clears_key_with_warning() {
        let path = temp_path();
        let mut settings = mimo_settings();
        settings.asr.api_key = "dpapi:!!!非法".to_string();
        let json = serde_json::to_string_pretty(&settings).unwrap();
        fs::write(&path, &json).unwrap();
        let store = ConfigStore::new(&path);
        let (back, warnings) = store.load_with_warning();
        assert!(back.asr.api_key.is_empty(), "坏密文应置空：{}", back.asr.api_key);
        assert_eq!(back.summarizer.api_key, "sk-test-456");
        assert!(
            warnings.iter().any(|w| w.contains(KEY_DECRYPT_WARNING)),
            "应有密钥解密警告：{warnings:?}"
        );
        let _ = fs::remove_file(&path);
    }

    // 测试 4：损坏 JSON → 生成 .bak 文件、返回默认值、给出警告
    #[test]
    fn corrupt_json_backs_up_and_falls_back_to_default() {
        let path = temp_path();
        let broken = "{ 不是合法 JSON";
        fs::write(&path, broken).unwrap();
        let store = ConfigStore::new(&path);
        let (settings, warnings) = store.load_with_warning();
        assert_eq!(settings.summarizer.model, "mimo-v2.6-flash");
        assert!(settings.asr.api_key.is_empty());
        assert!(
            warnings.iter().any(|w| w.contains("配置文件已损坏") && w.contains(".bak-")),
            "应有损坏备份警告：{warnings:?}"
        );
        // 原文件已改名为 config.json.bak-<时间戳>，内容原样保留
        let dir = path.parent().unwrap();
        let backup = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .find(|name| name.starts_with("config.json.bak-"))
            .expect("应生成 .bak 备份文件");
        assert_eq!(
            fs::read_to_string(dir.join(&backup)).unwrap(),
            broken,
            "备份文件应保留原始内容"
        );
        assert!(!path.exists(), "损坏文件应被改名移走");
        let _ = fs::remove_dir_all(dir);
    }

    // 二次 load（文件已备份走默认值）不再产生新警告
    #[test]
    fn corrupt_backup_happens_once() {
        let path = temp_path();
        fs::write(&path, "{ 不是合法 JSON").unwrap();
        let store = ConfigStore::new(&path);
        let _ = store.load_with_warning();
        let (_, warnings) = store.load_with_warning();
        assert!(warnings.is_empty());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
