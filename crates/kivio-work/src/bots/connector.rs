//! Shared silent outbound reply protocol for Kivio Bots.
//!
//! External IM channels are managed via the global IM pool (`im.sqlite`). This module retains
//! only the canonical `NO_REPLY` silent-suppression contract shared across Bots, IM, and schedules.

pub const SILENT_NO_REPLY_TOKEN: &str = "NO_REPLY";

/// Exact `NO_REPLY` protocol: when a Bot decides an external group message or silent turn
/// needs no reply, returning `NO_REPLY` (or empty whitespace) suppresses outbound dispatch cleanly.
pub fn should_suppress_outbound_reply(reply_text: &str) -> bool {
    let trimmed = reply_text.trim();
    trimmed.is_empty() || trimmed == SILENT_NO_REPLY_TOKEN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_no_reply_protocol_suppresses_empty_and_exact_token() {
        assert!(should_suppress_outbound_reply(""));
        assert!(should_suppress_outbound_reply("   \n\t "));
        assert!(should_suppress_outbound_reply("NO_REPLY"));
        assert!(should_suppress_outbound_reply("  NO_REPLY \n"));
        assert!(!should_suppress_outbound_reply("NO_REPLY 附带说明"));
        assert!(!should_suppress_outbound_reply("收到，马上处理"));
    }
}
