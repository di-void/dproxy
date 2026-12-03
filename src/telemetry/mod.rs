// telemetry

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Cheap-to-clone handle to a shared active-connection counter.
#[derive(Clone, Default)]
pub struct ActiveConns(Arc<AtomicUsize>);

/// RAII guard: +1 when created, -1 when dropped.
pub struct ConnGuard(Arc<AtomicUsize>);

impl ActiveConns {
    pub fn enter(&self) -> ConnGuard {
        // no *other* memory needs to be visible
        // to whoever reads this number, so Relaxed is fine
        let _ = self.0.fetch_add(1, Ordering::Relaxed);
        ConnGuard(Arc::clone(&self.0))
    }

    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_and_drop() {
        let conns = ActiveConns::default();
        let g1 = conns.enter();
        let g2 = conns.enter();
        assert_eq!(conns.get(), 2);
        drop(g1);
        assert_eq!(conns.get(), 1);
        drop(g2);
        assert_eq!(conns.get(), 0);
    }

    #[test]
    fn clones_share_the_count() {
        let conns = ActiveConns::default();
        let other = conns.clone();
        let _g = other.enter();
        assert_eq!(conns.get(), 1);
    }

    #[tokio::test]
    async fn guard_released_when_task_panics() {
        let conns = ActiveConns::default();
        let guard = conns.enter();
        let res = tokio::spawn(async move {
            let _guard = guard;
            panic!("connection handler blew up");
        })
        .await;
        assert!(res.is_err());
        assert_eq!(conns.get(), 0);
    }

    #[test]
    fn concurrent_enter_drop_balances() {
        let conns = ActiveConns::default();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..10_000 {
                        let _g = conns.enter();
                    }
                });
            }
        });
        assert_eq!(conns.get(), 0);
    }
}
