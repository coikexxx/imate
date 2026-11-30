//! 瞬时故障细分类与有界退避重试策略。
//! 宁可漏判为不可重试，也绝不对已产生工具副作用或清理未完成的回合重跑。

use std::time::Duration;

use tokio::sync::watch;

use crate::runner::RunOutcome;

pub const MAX_TRANSIENT_RETRIES: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureClass {
    /// 可安全退避重试的瞬时上游/网络故障（仅限无工具副作用且清理完整的失败回合）。
    Transient { reason: &'static str, delay_secs: u64 },
    /// 不可自动重试的硬错误（认证、模型非法、权限拒绝、工具失败、超时、取消、清理未完成）。
    Permanent,
}

pub fn classify_failure(outcome: &RunOutcome, attempt: u8) -> FailureClass {
    if attempt >= MAX_TRANSIENT_RETRIES
        || outcome.status != "failed"
        || !outcome.cleanup_complete
        || outcome.tool_seen
        || outcome.denial.is_some()
    {
        return FailureClass::Permanent;
    }
    let Some(error) = outcome.error.as_deref() else {
        return FailureClass::Permanent;
    };
    let lower = error.to_lowercase();
    // 认证、计费、会话缺失、权限拒绝或 4xx 参数错误一律视为不可重试。
    if [
        "401", "unauthorized", "403", "forbidden", "402", "payment required",
        "400", "bad request", "404", "not found", "invalid api key", "authentication",
        "permission denied", "权限被拒绝", "权限不足",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || crate::chat::mentions_missing_session(error)
    {
        return FailureClass::Permanent;
    }

    if ["429", "rate limit", "rate_limit", "too many requests", "overloaded"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        let delay_secs = parse_retry_after(&lower).unwrap_or(if attempt == 0 { 3 } else { 8 });
        return FailureClass::Transient { reason: "上游限流", delay_secs };
    }

    if ["502", "503", "504", "bad gateway", "service unavailable", "gateway timeout", "temporarily unavailable"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        let delay_secs = if attempt == 0 { 2 } else { 5 };
        return FailureClass::Transient { reason: "上游服务暂不可用", delay_secs };
    }

    if [
        "connection reset", "econnreset", "econnrefused", "etimedout",
        "connection refused", "connection closed", "broken pipe", "network error",
        "error sending request",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        let delay_secs = if attempt == 0 { 2 } else { 5 };
        return FailureClass::Transient { reason: "网络瞬时中断", delay_secs };
    }

    FailureClass::Permanent
}

/// 从错误文本中提取 `retry-after: N` 或 `retry after N`（秒），夹紧在 1..=30 秒。
fn parse_retry_after(lower: &str) -> Option<u64> {
    for marker in ["retry-after:", "retry-after ", "retry after:", "retry after "] {
        let Some(pos) = lower.find(marker) else { continue };
        let tail = lower[pos + marker.len()..].trim_start();
        let digits: String = tail.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if let Ok(secs) = digits.parse::<u64>() {
            if secs > 0 {
                return Some(secs.clamp(1, 30));
            }
        }
    }
    None
}

/// 退避等待期间监听取消信号；若被停止则立即返回 `false`，等待完成返回 `true`。
pub async fn wait_with_cancellation(delay: Duration, cancellation: &mut watch::Receiver<bool>) -> bool {
    if *cancellation.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => !*cancellation.borrow(),
        changed = cancellation.changed() => {
            if changed.is_err() { false } else { !*cancellation.borrow() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{Denial, DenialSource};

    fn failed(error: &str) -> RunOutcome {
        RunOutcome {
            status: "failed".into(),
            session_id: None,
            final_text: String::new(),
            partial_text: String::new(),
            usage: None,
            exit_code: Some(1),
            error: Some(error.into()),
            tool_seen: false,
            cleanup_complete: true,
            denial: None,
        }
    }

    #[test]
    fn rate_limit_uses_retry_after_or_default_backoff() {
        assert_eq!(
            classify_failure(&failed("HTTP 429 Too Many Requests; retry-after: 12"), 0),
            FailureClass::Transient { reason: "上游限流", delay_secs: 12 }
        );
        assert_eq!(
            classify_failure(&failed("Rate limit exceeded, retry after 999s"), 0),
            FailureClass::Transient { reason: "上游限流", delay_secs: 30 }
        );
        assert_eq!(
            classify_failure(&failed("429 overloaded"), 0),
            FailureClass::Transient { reason: "上游限流", delay_secs: 3 }
        );
        assert_eq!(
            classify_failure(&failed("429 overloaded"), 1),
            FailureClass::Transient { reason: "上游限流", delay_secs: 8 }
        );
    }

    #[test]
    fn transient_network_and_5xx_increase_delay_and_stop_at_limit() {
        assert_eq!(
            classify_failure(&failed("HTTP 503 Service Unavailable"), 0),
            FailureClass::Transient { reason: "上游服务暂不可用", delay_secs: 2 }
        );
        assert_eq!(
            classify_failure(&failed("Connection reset by peer (ECONNRESET)"), 1),
            FailureClass::Transient { reason: "网络瞬时中断", delay_secs: 5 }
        );
        assert_eq!(
            classify_failure(&failed("HTTP 503 Service Unavailable"), MAX_TRANSIENT_RETRIES),
            FailureClass::Permanent
        );
    }

    #[test]
    fn side_effects_incomplete_cleanup_and_hard_errors_are_never_retried() {
        let mut with_tool = failed("HTTP 503 Service Unavailable");
        with_tool.tool_seen = true;
        assert_eq!(classify_failure(&with_tool, 0), FailureClass::Permanent);

        let mut dirty = failed("HTTP 503 Service Unavailable");
        dirty.cleanup_complete = false;
        assert_eq!(classify_failure(&dirty, 0), FailureClass::Permanent);

        let mut denied = failed("429 rate limit");
        denied.denial = Some(Denial { tool: "Bash".into(), detail: "denied".into(), source: DenialSource::Adapter });
        assert_eq!(classify_failure(&denied, 0), FailureClass::Permanent);

        let mut timeout = failed("HTTP 504 Gateway Timeout");
        timeout.status = "timeout".into();
        assert_eq!(classify_failure(&timeout, 0), FailureClass::Permanent);

        for hard in [
            "HTTP 401 Unauthorized",
            "HTTP 403 Forbidden",
            "HTTP 402 Payment Required",
            "HTTP 404 Model not found",
            "No conversation found with session ID: abc",
            "权限被拒绝",
        ] {
            assert_eq!(classify_failure(&failed(hard), 0), FailureClass::Permanent, "{hard}");
        }
    }

    #[tokio::test]
    async fn wait_with_cancellation_returns_immediately_when_cancelled() {
        let (tx, mut rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            wait_with_cancellation(Duration::from_secs(30), &mut rx).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = tx.send(true);
        assert!(!handle.await.unwrap());
    }
}
