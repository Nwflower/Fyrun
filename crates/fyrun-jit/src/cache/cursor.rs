use super::{Cache, FastTlbBanks};

#[derive(Default)]
pub(crate) struct CacheCursor {
    seen_cache_epoch: u64,
    seen_evict_seq: u64,
    seen_pages: usize,
    seen_tail: u64,
}

impl CacheCursor {
    pub fn sync(&mut self, cache: &Cache, fast: &mut FastTlbBanks) {
        if self.seen_cache_epoch != cache.epoch || self.seen_evict_seq != cache.evict_seq {
            // Clearing context tags alone leaves the actual RX targets live.
            fast.clear_all_ibtc();
            fast.clear_all_ibtc_ctx();
            if self.seen_cache_epoch != cache.epoch {
                self.seen_pages = 0;
            }
            if self.seen_evict_seq != cache.evict_seq {
                // A transient page may have been published and write-evicted
                // between entries, leaving a dirty page but no tail to replay.
                for &page in &cache.dirty_code_pages {
                    fast.evict_ic_clean_page_all(page);
                }
            }
            self.seen_cache_epoch = cache.epoch;
            self.seen_evict_seq = cache.evict_seq;
        }
        // A peer may have published code over a writable or IC-clean mapping
        // in any ASID bank since this CPU last entered native code.
        for &page in &cache.published_pages[self.seen_pages..] {
            fast.evict_physical_page_all(page);
        }
        self.seen_pages = cache.published_pages.len();
        if self.seen_tail != cache.tail_seq {
            // Only the latest tail can run under this read lock. Replaced
            // prefixes have no entries, incoming edges or IBTC targets.
            // A write-evicted prefix is covered by the dirty replay above.
            if let Some(tail) = &cache.tail {
                fast.evict_physical_page_all(tail.key.physical_page);
            }
            self.seen_tail = cache.tail_seq;
        }
    }
}
