use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, NO_PAD_INDIFFERENT};
use base64::Engine;

const BOT_ID: GeneralPurpose = GeneralPurpose::new(&STANDARD, NO_PAD_INDIFFERENT);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    Bot { bot_id: String },
    Bearer { bot_id: String },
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
            let bot_id = extract_bot_id(token).unwrap_or_default();
            Self::Bearer { bot_id }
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
        let auth = Auth::from_header("Bearer MTIzNDU2Nzg5.Zm9v.YmFy");
        match auth {
            Auth::Bearer { bot_id } => assert_eq!(bot_id, "123456789"),
            other => panic!("expected Bearer, got {other:?}"),
        }
    }

    #[test]
    fn parse_invalid_header() {
        assert_eq!(Auth::from_header("InvalidScheme token"), Auth::None);
    }
}
