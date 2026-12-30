//! 统一的指数退避重试策略（支持 `Retry-After` 与抖动 jitter），供 `runtime` 与 `compaction` 共用。

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::error::CoreError;

/// 控制退避重试次数与延迟上下限的配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetryBackoff {
    /// 最大重试次数（不含首次尝试）。
    pub max_retries: u32,
    /// 基础退避间隔。
    pub base_delay: Duration,
    /// 退避与 `Retry-After` 的最大延迟上限。
    pub max_delay: Duration,
}

impl RetryBackoff {
    /// 计算第 `attempt` 次（从 0 开始）重试应等待的退避时长。
    ///
    /// - 若上游返回 `retry_after`，优先尊重该值并按 `max_delay` 截顶；
    /// - 否则使用 `base_delay * 2^attempt`（截顶至 `max_delay`）并施加 Equal Jitter
    ///   （`[delay / 2, delay]`），防止多代理并发惊群效应。
    pub(crate) fn delay_for(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let base_cap = if let Some(explicit) = retry_after {
            return explicit.min(self.max_delay);
        } else {
            let shift = attempt.min(8);
            let factor = 1_u32.checked_shl(shift).unwrap_or(256);
            self.base_delay.saturating_mul(factor).min(self.max_delay)
        };
        apply_equal_jitter(base_cap)
    }

    /// 按预先计算好的退避时长执行可取消睡眠；若期间 `cancel` 触发则返回 [`CoreError::Cancelled`]。
    pub(crate) async fn sleep_duration(
        cancel: &CancellationToken,
        delay: Duration,
    ) -> Result<Duration, CoreError> {
        if delay.is_zero() {
            return Ok(delay);
        }
        tokio::select! {
            () = cancel.cancelled() => Err(CoreError::Cancelled),
            () = tokio::time::sleep(delay) => Ok(delay),
        }
    }

    /// 按退避时长执行可取消睡眠；若期间 `cancel` 触发则返回 [`CoreError::Cancelled`]。
    pub(crate) async fn sleep(
        &self,
        cancel: &CancellationToken,
        attempt: u32,
        retry_after: Option<Duration>,
    ) -> Result<Duration, CoreError> {
        let delay = self.delay_for(attempt, retry_after);
        Self::sleep_duration(cancel, delay).await
    }
}

/// Equal Jitter：保留一半确定性退避，另一半在 `[0, half]` 间均匀随机采样。
fn apply_equal_jitter(delay: Duration) -> Duration {
    let millis = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
    if millis <= 1 {
        return delay;
    }
    let half = millis / 2;
    let extra = fastrand::u64(0..=millis.saturating_sub(half));
    Duration::from_millis(half.saturating_add(extra))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_respects_retry_after_and_bounds_jitter() {
        let backoff = RetryBackoff {
            max_retries: 3,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(5),
        };
        assert_eq!(
            backoff.delay_for(0, Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
        assert_eq!(
            backoff.delay_for(0, Some(Duration::from_secs(99))),
            Duration::from_secs(5)
        );

        for _ in 0..32 {
            let d0 = backoff.delay_for(0, None);
            assert!(d0 >= Duration::from_millis(100) && d0 <= Duration::from_millis(200));
            let d2 = backoff.delay_for(2, None);
            assert!(d2 >= Duration::from_millis(400) && d2 <= Duration::from_millis(800));
        }
    }
}
