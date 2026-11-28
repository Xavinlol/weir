use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, NO_PAD_INDIFFERENT};
use base64::Engine;
use weir_ratelimit::route::fnv1a;

const BOT_ID: GeneralPurpose = GeneralPurpose::new(&STANDARD, NO_PAD_INDIFFERENT);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    Bot { bot_id: String },
    Bearer { token_key: String },
    None,
}

impl Auth {
    pub fn from_header(value: &str) -> Self {
        let value = value.trim();

        if let Some(token) = value
            .strip_prefix("Bot ")
            .or_else(|| value.strip_prefix("bot "))
        {
            let bot_id = extract_bot_id(token).unwrap_or_default();
            Self::Bot { bot_id }
        } else if let Some(token) = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
        {
            Self::Bearer {
                token_key: format!("bearer:{:016x}", fnv1a(token)),
            }
        } else {
            Self::None
        }
    }
}

fn extract_bot_id(token: &str) -> Option<String> {
    let first_segment = token.split('.').next()?;
    let decoded = BOT_ID.decode(first_segment).ok()?;
    let id_str = String::from_utf8(decoded).ok()?;

    if !id_str.is_empty() && id_str.bytes().all(|b| b.is_ascii_digit()) {
        Some(id_str)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot_id(header: &str) -> String {
        match Auth::from_header(header) {
            Auth::Bot { bot_id } => bot_id,
            other => panic!("expected Bot, got {other:?}"),
        }
    }

    #[test]
    fn parse_bot_token() {
        assert_eq!(bot_id("Bot MTIzNDU2Nzg5.Zm9v.YmFy"), "123456789");
    }

    #[test]
    fn parse_bot_token_any_id_length() {
        assert_eq!(
            bot_id("Bot MTIzNDU2Nzg5MDEyMzQ1Njc4OQ.Zm9v.YmFy"),
            "1234567890123456789"
        );
        assert_eq!(
            bot_id("Bot MTIzNDU2Nzg5MDEyMzQ1Njc.Zm9v.YmFy"),
            "12345678901234567"
        );
        assert_eq!(
            bot_id("Bot MTIzNDU2Nzg5MDEyMzQ1Njc4OQ==.Zm9v.YmFy"),
            "1234567890123456789"
        );
    }

    #[test]
    fn parse_bearer_token() {
        let a = Auth::from_header("Bearer opaque-access-token");
        let b = Auth::from_header("Bearer another-access-token");
        assert!(matches!(&a, Auth::Bearer { token_key } if token_key.starts_with("bearer:")));
        assert_eq!(a, Auth::from_header("bearer opaque-access-token"));
        assert_ne!(a, b);
    }

    #[test]
    fn parse_invalid_header() {
        assert_eq!(Auth::from_header("InvalidScheme token"), Auth::None);
    }
}
