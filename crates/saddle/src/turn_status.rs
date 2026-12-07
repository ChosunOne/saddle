use serde_json::{Value, json};
use std::time::Instant;

use crate::provider::Quota;

pub(crate) struct TurnStatus {
    pub(crate) started: Instant,
    pub(crate) context_tokens: u64,
    pub(crate) context_window: u64,
    pub(crate) quota: Option<(Instant, Quota)>,
}

impl TurnStatus {
    pub(crate) fn observe_quota(&mut self, quota: &Quota) {
        if !quota.is_empty()
            && (self
                .quota
                .as_ref()
                .is_none_or(|(_, previous)| previous.windows.is_empty())
                || !quota.windows.is_empty())
        {
            self.quota = Some((Instant::now(), quota.clone()));
        }
    }

    pub(crate) fn report(&self, now: Instant) -> Value {
        let millis = |since| now.saturating_duration_since(since).as_millis();
        json!({
            "elapsed_ms": millis(self.started),
            "context": {
                "estimated_tokens": self.context_tokens,
                "window_tokens": self.context_window,
                "remaining_tokens_estimate": self.context_window.saturating_sub(self.context_tokens),
            },
            "quota": self.quota.as_ref().map(|(at, quota)| {
                let windows: Vec<_> = quota.windows.iter().map(|window| json!({
                    "label": window.label,
                    "remaining_percent": window.percent,
                    "reset_at": window.reset.as_deref().and_then(reset_at),
                })).collect();
                json!({
                    "observed_ms_ago": millis(*at),
                    "windows": windows,
                    "remaining_tokens": quota.tokens,
                    "token_limit": quota.tokens_limit,
                    "remaining_requests": quota.requests,
                    "request_limit": quota.requests_limit,
                    "remaining_percent": quota.percent,
                    "reset_at": quota.reset.as_deref().and_then(reset_at),
                })
            }),
        })
    }
}

fn reset_at(value: &str) -> Option<&str> {
    humantime::parse_rfc3339(value).ok().map(|_| value)
}

#[cfg(test)]
mod tests {
    use super::TurnStatus;
    use crate::provider::{Quota, QuotaWindow};
    use std::time::{Duration, Instant};

    #[test]
    fn reports_monotonic_elapsed_context_and_only_observed_quota() {
        let start = Instant::now() - Duration::from_secs(2);
        let mut status = TurnStatus {
            started: start,
            context_tokens: 110,
            context_window: 100,
            quota: None,
        };
        let report = status.report(start + Duration::from_millis(1_250));
        assert_eq!(report["elapsed_ms"], 1250);
        assert_eq!(report["context"]["remaining_tokens_estimate"], 0);
        assert!(report["quota"].is_null());

        status.observe_quota(&Quota {
            windows: vec![QuotaWindow {
                label: "weekly".into(),
                percent: 39.5,
                reset: None,
            }],
            ..Quota::default()
        });
        status.observe_quota(&Quota::default());
        let report = status.report(Instant::now());
        assert_eq!(report["quota"]["windows"][0]["remaining_percent"], 39.5);
    }
}
