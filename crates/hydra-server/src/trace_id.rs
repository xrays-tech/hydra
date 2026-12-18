//! Process-unique request trace ids.
//!
//! A process-unique prefix (pid + boot nanos) plus a process-wide monotonic
//! sequence. The format stays inside `[A-Za-z0-9._:-]` and below
//! `MAX_RELAYED_TRACE_ID` so the admin relayed-trace-id validation accepts it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(0);
static PREFIX: OnceLock<String> = OnceLock::new();

fn prefix() -> &'static str {
    PREFIX.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{:x}{:x}", std::process::id(), nanos)
    })
}

/// Generate a per-request trace id, unique across threads, restarts and
/// concurrent processes (pid + boot time + monotonic sequence).
pub fn new_trace_id() -> String {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("hydra-{}-{seq:x}", prefix())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn concurrent_ids_are_unique() {
        let mut handles = Vec::new();
        for _ in 0..8 {
            handles.push(std::thread::spawn(|| {
                (0..1000).map(|_| new_trace_id()).collect::<HashSet<_>>()
            }));
        }
        let mut all = HashSet::new();
        for h in handles {
            let ids = h.join().expect("thread");
            assert_eq!(ids.len(), 1000);
            all.extend(ids);
        }
        assert_eq!(all.len(), 8000, "trace ids must not collide");
        assert!(all.iter().all(|id| id.starts_with("hydra-")));
        assert!(all.iter().all(|id| {
            id.len() <= 64
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        }));
    }

    #[test]
    fn prefix_is_process_unique_and_sequence_is_monotonic() {
        let a = new_trace_id();
        let b = new_trace_id();
        assert_ne!(a, b);
        let pa = a.rsplit_once('-').map(|(p, _)| p).unwrap_or("");
        let pb = b.rsplit_once('-').map(|(p, _)| p).unwrap_or("");
        assert_eq!(pa, pb, "one process shares one prefix");
        let sa = u64::from_str_radix(a.rsplit_once('-').map(|(_, s)| s).unwrap_or("0"), 16)
            .expect("hex seq");
        let sb = u64::from_str_radix(b.rsplit_once('-').map(|(_, s)| s).unwrap_or("0"), 16)
            .expect("hex seq");
        assert!(sb > sa, "sequence must advance: {a} then {b}");
    }
}
