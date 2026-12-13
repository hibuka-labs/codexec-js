//! One worker per session, LRU-bounded.
//!
//! A `Tool` is shared across sessions (the host's own and every sub-agent's),
//! but interpreter state must not be. The pool keys workers by the caller's
//! session id and evicts the least-recently-used one past the cap.

use crate::bridge::HostCalls;
use crate::engine::{Limits, Worker};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// How many sessions keep a resident interpreter.
pub const MAX_RESIDENT_SESSIONS: usize = 16;

struct Resident {
    worker: Arc<Worker>,
    used: u64,
}

/// A bounded, per-session pool of resident workers.
pub struct Pool {
    calls: Arc<dyn HostCalls>,
    limits: Limits,
    sessions: std::sync::Mutex<HashMap<String, Resident>>,
    tick: AtomicU64,
}

impl Pool {
    pub fn new(calls: Arc<dyn HostCalls>, limits: Limits) -> Self {
        Self {
            calls,
            limits,
            sessions: std::sync::Mutex::new(HashMap::new()),
            tick: AtomicU64::new(0),
        }
    }

    /// The worker for `session`, creating it on first use.
    pub fn worker_for(&self, session: &str) -> Result<Arc<Worker>, String> {
        let tick = self.tick.fetch_add(1, Ordering::SeqCst) + 1;
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(entry) = map.get_mut(session) {
            entry.used = tick;
            return Ok(Arc::clone(&entry.worker));
        }

        // Evict the least-recently-used session when at the cap.
        while map.len() >= MAX_RESIDENT_SESSIONS {
            let victim = map
                .iter()
                .min_by_key(|(_, r)| r.used)
                .map(|(k, _)| k.clone());
            match victim {
                Some(key) => {
                    if let Some(old) = map.remove(&key) {
                        old.worker.shutdown();
                    }
                }
                None => break,
            }
        }

        let worker = Arc::new(Worker::spawn(Arc::clone(&self.calls), self.limits)?);
        map.insert(
            session.to_string(),
            Resident {
                worker: Arc::clone(&worker),
                used: tick,
            },
        );
        Ok(worker)
    }

    /// Drop every worker (shutdown).
    pub fn shutdown_all(&self) {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        for (_, r) in map.drain() {
            r.worker.shutdown();
        }
    }

    pub fn resident_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn evicts_past_the_cap() {
        let pool = Pool::new(
            Arc::new(crate::engine::testing::EchoCalls::default()),
            Limits::default(),
        );
        for i in 0..(MAX_RESIDENT_SESSIONS + 3) {
            pool.worker_for(&format!("s{i}")).expect("spawn");
        }
        assert_eq!(pool.resident_count(), MAX_RESIDENT_SESSIONS);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_same_session_gets_the_same_worker() {
        let pool = Pool::new(
            Arc::new(crate::engine::testing::EchoCalls::default()),
            Limits::default(),
        );
        let a = pool.worker_for("s1").expect("spawn");
        let b = pool.worker_for("s1").expect("spawn");
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(pool.resident_count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn eviction_takes_the_least_recently_used_session() {
        let pool = Pool::new(
            Arc::new(crate::engine::testing::EchoCalls::default()),
            Limits::default(),
        );
        for i in 0..MAX_RESIDENT_SESSIONS {
            pool.worker_for(&format!("s{i}")).expect("spawn");
        }
        // Touch s0 so s1 becomes the coldest.
        let touched = pool.worker_for("s0").expect("spawn");
        let evicted = pool.worker_for("new").expect("spawn");
        assert!(!Arc::ptr_eq(&touched, &evicted));
        assert_eq!(pool.resident_count(), MAX_RESIDENT_SESSIONS);

        // s1 is gone, so asking again builds a fresh worker; s0 survives.
        let reborn = pool.worker_for("s1").expect("spawn");
        let s0_again = pool.worker_for("s0").expect("spawn");
        assert!(Arc::ptr_eq(&touched, &s0_again));
        assert_eq!(pool.resident_count(), MAX_RESIDENT_SESSIONS);
        assert!(!Arc::ptr_eq(&reborn, &touched));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_all_empties_the_pool() {
        let pool = Pool::new(
            Arc::new(crate::engine::testing::EchoCalls::default()),
            Limits::default(),
        );
        pool.worker_for("a").expect("spawn");
        pool.worker_for("b").expect("spawn");
        pool.shutdown_all();
        assert_eq!(pool.resident_count(), 0);
    }
}
