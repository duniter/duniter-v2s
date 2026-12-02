// Copyright 2021 Axiom-Team
//
// This file is part of Duniter-v2S.
//
// Duniter-v2S is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, version 3 of the License.
//
// Duniter-v2S is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with Duniter-v2S. If not, see <https://www.gnu.org/licenses/>.

//! Allocator tuning and reclamation after sustained major sync.

use common_runtime::{Block, BlockNumber};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, sleep};

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[repr(transparent)]
struct MallocConf(*const std::ffi::c_char);

// SAFETY: The wrapped pointer references a static NUL-terminated C string literal.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe impl Sync for MallocConf {}

// jemalloc reads this exported `const char *` symbol during initialization, before main.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[used]
#[unsafe(export_name = "_rjem_malloc_conf")]
static MALLOC_CONF: MallocConf =
    MallocConf(c"narenas:4,background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0".as_ptr());

pub(crate) async fn watch_sync(
    sync: Arc<sc_network_sync::SyncingService<Block>>,
    best_number: impl Fn() -> BlockNumber + Send,
    backend: Arc<sc_service::TFullBackend<Block>>,
) {
    let mut state = Reclamation::default();
    loop {
        sleep(Duration::from_secs(1)).await;
        let Ok(status) = sync.status().await else {
            return;
        };
        let (major, drained) = evaluate_sync_status(&status, best_number());
        if state.observe(Instant::now(), major, drained) {
            let backend = backend.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                backend.reset_trie_cache();
                #[cfg(all(target_os = "linux", target_env = "gnu"))]
                purge_allocator_arenas();
            })
            .await
            {
                log::warn!("Post-sync memory reclamation task failed: {error}");
            }
        }
    }
}

fn evaluate_sync_status(
    status: &sc_network_sync::SyncStatus<Block>,
    best_number: BlockNumber,
) -> (bool, bool) {
    let major = status.state.is_major_syncing()
        || status.warp_sync.is_some()
        || status.state_sync.is_some();
    // Allow a 1-block live tip lag so normal 6-second block arrivals do not starve
    // the 10-second quiet debounce window on a synced node.
    let drained = !major
        && status.queued_blocks <= 1
        && status.num_peers > 0
        && status
            .best_seen_block
            .is_none_or(|target| best_number.saturating_add(1) >= target);
    (major, drained)
}

#[derive(Default)]
struct Reclamation {
    major_since: Option<Instant>,
    quiet_since: Option<Instant>,
    armed: bool,
}

impl Reclamation {
    fn observe(&mut self, now: Instant, major: bool, drained: bool) -> bool {
        if major {
            self.quiet_since = None;
            if now.duration_since(*self.major_since.get_or_insert(now)) >= Duration::from_secs(5) {
                self.armed = true;
            }
        } else {
            self.major_since = None;
            if self.armed && drained {
                if now.duration_since(*self.quiet_since.get_or_insert(now))
                    >= Duration::from_secs(10)
                {
                    *self = Self::default();
                    return true;
                }
            } else {
                self.quiet_since = None;
            }
        }
        false
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn purge_allocator_arenas() -> i32 {
    // Flush the current blocking worker's tcache first so small objects dropped by
    // `reset_trie_cache()` return to arenas before purging dirty pages.
    // SAFETY: `thread.tcache.flush` takes no arguments and writes no output.
    let flush_result = unsafe {
        tikv_jemalloc_sys::mallctl(
            c"thread.tcache.flush".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if flush_result != 0 {
        log::warn!("Could not flush allocator thread cache after major sync: {flush_result}");
    }

    // SAFETY: 4096 is MALLCTL_ARENAS_ALL in jemalloc's public API. The purge
    // command takes no arguments and returns no value through the pointers.
    let result = unsafe {
        tikv_jemalloc_sys::mallctl(
            c"arena.4096.purge".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        log::warn!("Could not purge allocator arenas after major sync: {result}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_network_sync::{SyncState, SyncStatus};

    fn idle_status(
        best_seen_block: Option<BlockNumber>,
        num_peers: u32,
        queued_blocks: u32,
    ) -> SyncStatus<Block> {
        SyncStatus {
            state: SyncState::Idle,
            best_seen_block,
            num_peers,
            queued_blocks,
            state_sync: None,
            warp_sync: None,
        }
    }

    #[test]
    fn reclaims_only_once_after_a_quiet_period() {
        let start = Instant::now();
        let mut state = Reclamation::default();
        let mut due = |seconds, major, drained| {
            state.observe(start + Duration::from_secs(seconds), major, drained)
        };
        assert!(!due(0, true, false));
        assert!(!due(2, false, true));
        assert!(!due(12, false, true));
        for t in [20, 60] {
            assert!(!due(t, true, false));
            assert!(!due(t + 5, true, false));
            assert!(!due(t + 6, false, true));
            assert!(!due(t + 15, false, false));
            assert!(!due(t + 16, false, true));
            assert!(!due(t + 25, false, true));
            assert!(due(t + 26, false, true));
            assert!(!due(t + 36, false, true));
        }
    }

    #[test]
    fn live_single_block_advancement_does_not_starve_reclamation() {
        let start = Instant::now();
        let mut state = Reclamation::default();

        // Arm after 5 seconds of major sync.
        let syncing = SyncStatus {
            state: SyncState::Downloading { target: 1000 },
            best_seen_block: Some(1000),
            num_peers: 4,
            queued_blocks: 64,
            state_sync: None,
            warp_sync: None,
        };
        for s in 0..=5 {
            let (major, drained) = evaluate_sync_status(&syncing, 500 + s as u32 * 50);
            assert!(major);
            assert!(!drained);
            assert!(!state.observe(start + Duration::from_secs(s), major, drained));
        }

        // Caught up on a live 6-second chain: tip advances by 1 block and queues 1 block
        // mid-window, which must not reset the 10-second quiet timer.
        for offset in 0..10 {
            let (best, seen, queued) = match offset {
                4 => (1000, Some(1001), 1),
                5..=8 => (1001, Some(1001), 0),
                9 => (1001, Some(1002), 1),
                _ => (1000, Some(1000), 0),
            };
            let status = idle_status(seen, 4, queued);
            let (major, drained) = evaluate_sync_status(&status, best);
            assert!(!major);
            assert!(drained, "offset {offset} should remain drained");
            assert!(!state.observe(start + Duration::from_secs(6 + offset), major, drained));
        }
        let status = idle_status(Some(1002), 4, 0);
        let (major, drained) = evaluate_sync_status(&status, 1002);
        assert!(state.observe(start + Duration::from_secs(16), major, drained));

        // Larger lag or deeper queue must still be treated as not drained.
        let (major, drained) = evaluate_sync_status(&idle_status(Some(1004), 4, 0), 1002);
        assert!(!major);
        assert!(!drained);
        let (major, drained) = evaluate_sync_status(&idle_status(Some(1002), 4, 2), 1002);
        assert!(!major);
        assert!(!drained);
        let (major, drained) = evaluate_sync_status(&idle_status(Some(1002), 0, 0), 1002);
        assert!(!major);
        assert!(!drained);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn jemalloc_conf_and_purge_are_active() {
        fn read_opt<T: Default>(name: &std::ffi::CStr) -> T {
            let mut value = T::default();
            let mut size = std::mem::size_of::<T>();
            // SAFETY: `value` and `size` match the expected jemalloc option type and length.
            let result = unsafe {
                tikv_jemalloc_sys::mallctl(
                    name.as_ptr(),
                    (&raw mut value).cast(),
                    &raw mut size,
                    std::ptr::null_mut(),
                    0,
                )
            };
            assert_eq!(result, 0, "mallctl({name:?}) failed with {result}");
            assert_eq!(size, std::mem::size_of::<T>());
            value
        }

        assert_eq!(read_opt::<u32>(c"opt.narenas"), 4);
        assert!(read_opt::<bool>(c"opt.background_thread"));
        assert_eq!(read_opt::<isize>(c"opt.dirty_decay_ms"), 1000);
        assert_eq!(read_opt::<isize>(c"opt.muzzy_decay_ms"), 0);
        assert_eq!(purge_allocator_arenas(), 0);
    }
}
