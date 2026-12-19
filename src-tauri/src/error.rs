// 统一错误类型
use serde::Serialize;

// 错误归属模块
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorScope {
    Audio,
    Asr,
    Summary,
    Storage,
    Session,
}

// 应用错误
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppError {
    pub scope: ErrorScope,
    pub message: String,
    pub recoverable: bool,
}

impl AppError {
    pub fn new(scope: ErrorScope, message: impl Into<String>) -> Self {
        Self {
            scope,
            // 错误信息会被推到界面/写进 meta：统一脱敏（S1 / 安全红线）
            message: redact_secrets(&message.into()),
            recoverable: true,
        }
    }

    pub fn fatal(scope: ErrorScope, message: impl Into<String>) -> Self {
        Self {
            scope,
            message: redact_secrets(&message.into()),
            recoverable: false,
        }
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.scope, self.message)
    }
}

impl std::error::Error for AppError {}

// 日志/错误信息脱敏（安全红线）：掩掉疑似 API 密钥。
// 密钥前缀约定见 domain::settings（sk- 按量 / tp-、ttp- Token Plan）；
// 只在词边界处匹配，避免误伤 http-、task- 这类普通词。
const KEY_PREFIXES: [&str; 3] = ["sk-", "tp-", "ttp-"];
const REDACTED: &str = "[已脱敏]";

pub fn redact_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    'scan: while i < bytes.len() {
        // 词边界：串首，或前一字符不是 ASCII 字母数字
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_boundary {
            for prefix in KEY_PREFIXES {
                if text[i..].starts_with(prefix) {
                    out.push_str(REDACTED);
                    i += prefix.len();
                    while i < bytes.len()
                        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    continue 'scan;
                }
            }
        }
        let ch = text[i..].chars().next().expect("合法 UTF-8 边界");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_masks_key_prefixes() {
        assert_eq!(
            redact_secrets("请求失败：invalid key sk-abc123XYZ 结束"),
            "请求失败：invalid key [已脱敏] 结束"
        );
        assert_eq!(redact_secrets("tp-123"), REDACTED);
        assert_eq!(redact_secrets("ttp-456-789"), REDACTED);
    }

    #[test]
    fn redact_keeps_ordinary_words_with_similar_substrings() {
        // http-tunnel / task- 命中子串 sk-、tp-，但前一字符是字母，不该误伤
        assert_eq!(redact_secrets("http-tunnel"), "http-tunnel");
        assert_eq!(redact_secrets("task-完成"), "task-完成");
        assert_eq!(redact_secrets("无密钥的普通日志行"), "无密钥的普通日志行");
    }
}
