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

pub(crate) fn observe_quota(
    held: &mut Option<(Instant, Quota)>,
    at: Instant,
    mut quota: Quota,
) -> bool {
    if quota.is_empty() || held.as_ref().is_some_and(|(previous, _)| *previous > at) {
        return false;
    }
    if let Some((_, previous)) = held {
        for window in &previous.windows {
            if !quota.windows.iter().any(|next| next.label == window.label) {
                quota.windows.push(window.clone());
            }
        }
    }
    *held = Some((at, quota));
    true
}

fn reset_at(value: &str) -> Option<&str> {
    humantime::parse_rfc3339(value).ok().map(|_| value)
}

#[cfg(test)]
mod tests {
    use super::{TurnStatus, observe_quota};
    use crate::provider::{Quota, QuotaWindow};
    use std::time::{Duration, Instant};

    #[test]
    fn partial_stream_updates_keep_other_windows_and_reject_older_lookups() {
        let now = Instant::now();
        let window = |label: &str, percent| QuotaWindow {
            label: label.into(),
            percent,
            reset: None,
        };
        let mut snapshot = None;
        let first = Quota {
            windows: vec![window("5h", 90.0), window("weekly", 75.0)],
            ..Quota::default()
        };
        assert!(observe_quota(&mut snapshot, now, first.clone()));
        assert!(observe_quota(
            &mut snapshot,
            now + Duration::from_secs(1),
            Quota {
                windows: vec![window("5h", 80.0)],
                ..Quota::default()
            },
        ));
        assert!(!observe_quota(&mut snapshot, now, first));
        assert_eq!(
            snapshot.unwrap().1.windows,
            [window("5h", 80.0), window("weekly", 75.0)]
        );
    }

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

        observe_quota(
            &mut status.quota,
            Instant::now(),
            Quota {
                windows: vec![QuotaWindow {
                    label: "weekly".into(),
                    percent: 39.5,
                    reset: None,
                }],
                ..Quota::default()
            },
        );
        observe_quota(&mut status.quota, Instant::now(), Quota::default());
        let report = status.report(Instant::now());
        assert_eq!(report["quota"]["windows"][0]["remaining_percent"], 39.5);
    }
}
