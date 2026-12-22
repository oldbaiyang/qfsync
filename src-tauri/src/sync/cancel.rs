//! 同步取消令牌：用于暂停 / 中断正在执行的同步。

use std::sync::Arc;

use tokio::sync::watch;

/// 可克隆的取消令牌。
///
/// 每个任务对应一个令牌：调用 [`CancelToken::cancel`] 后，所有通过
/// [`CancelToken::cancelled`] 等待的地方会立即被唤醒，[`CancelToken::is_cancelled`]
/// 变为 `true`；[`CancelToken::reset`] 恢复为未取消状态，供下次同步使用。
#[derive(Clone)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    /// 取消（可重复调用）。
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    /// 重置为未取消状态。
    pub fn reset(&self) {
        let _ = self.tx.send(false);
    }

    /// 是否已被取消。
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// 等待被取消；若已经取消则立即返回。
    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn test_cancel_wakes_waiter_and_reset() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());

        let waiter = {
            let t = token.clone();
            tokio::spawn(async move {
                t.cancelled().await;
            })
        };
        // 等待中的任务在取消前不会结束
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());

        token.cancel();
        assert!(token.is_cancelled());
        tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("取消后等待方应立即被唤醒")
            .unwrap();

        // 已取消状态下再次等待会立即返回
        tokio::time::timeout(Duration::from_millis(200), token.cancelled())
            .await
            .expect("已取消应立即返回");

        // reset 后可重新等待
        token.reset();
        assert!(!token.is_cancelled());
        let res = tokio::time::timeout(Duration::from_millis(100), token.cancelled()).await;
        assert!(res.is_err(), "reset 后不应立即返回");
    }
}
