//! Out-of-memory victim policy.
//!
//! The kernel only kills a user process after its own reclaim passes have
//! failed to restore a critical reserve.  Victim choice is intentionally
//! boring: protect PID 1, then pick the live address space with the largest
//! resident set; ties go to the higher PID.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub pid: u32,
    pub rss_bytes: u64,
    pub protected: bool,
}

impl Candidate {
    pub const EMPTY: Self = Self {
        pid: 0,
        rss_bytes: 0,
        protected: true,
    };
}

/// Pick the largest unprotected process.  Returns `None` when every
/// candidate is protected or the list is empty.
pub fn choose_victim(candidates: &[Candidate]) -> Option<u32> {
    let mut best: Option<Candidate> = None;
    for &candidate in candidates {
        if candidate.protected {
            continue;
        }
        let replace = match best {
            None => true,
            Some(current) => {
                candidate.rss_bytes > current.rss_bytes
                    || (candidate.rss_bytes == current.rss_bytes && candidate.pid > current.pid)
            }
        };
        if replace {
            best = Some(candidate);
        }
    }
    best.map(|candidate| candidate.pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_largest_unprotected_process() {
        let candidates = [
            Candidate {
                pid: 1,
                rss_bytes: 900,
                protected: true,
            },
            Candidate {
                pid: 7,
                rss_bytes: 100,
                protected: false,
            },
            Candidate {
                pid: 9,
                rss_bytes: 300,
                protected: false,
            },
        ];
        assert_eq!(choose_victim(&candidates), Some(9));
    }

    #[test]
    fn ties_use_higher_pid_and_all_protected_returns_none() {
        let candidates = [
            Candidate {
                pid: 4,
                rss_bytes: 100,
                protected: false,
            },
            Candidate {
                pid: 5,
                rss_bytes: 100,
                protected: false,
            },
            Candidate {
                pid: 1,
                rss_bytes: 999,
                protected: true,
            },
        ];
        assert_eq!(choose_victim(&candidates), Some(5));
        let protected = [Candidate {
            pid: 1,
            rss_bytes: 1,
            protected: true,
        }];
        assert_eq!(choose_victim(&protected), None);
        assert_eq!(choose_victim(&[]), None);
    }
}
