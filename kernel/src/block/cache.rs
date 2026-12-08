//! 固定容量、写穿透的公共块缓存。

use alloc::{boxed::Box, vec::Vec};

use super::{BLOCK_SIZE, BlockDevice, BlockError};

pub const MAX_CACHE_BLOCKS: usize = 16_384;
pub const DEFAULT_CACHE_BLOCKS: usize = 512;
const NONE: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheConfigError {
    /// 请求的缓存块数超出上限（`> MAX_CACHE_BLOCKS`）。
    InvalidCapacity,
    /// 内核堆内存不足，无法分配目标容量的缓存存储。
    NoMemory,
    /// 目标块设备不支持公共块缓存容量配置。
    Unsupported,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ControllerStats {
    pub read_submissions: u64,
    pub write_submissions: u64,
    pub flush_submissions: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub failures: u64,
    pub retries: u64,
    pub driver_cache_bytes: usize,
    pub driver_readahead_bytes: usize,
    pub driver_buffer_bytes: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockCacheStats {
    pub enabled: bool,
    pub capacity_blocks: usize,
    pub resident_blocks: usize,
    pub data_budget_bytes: usize,
    pub resident_data_bytes: usize,
    pub metadata_bytes: usize,
    pub total_cache_bytes: usize,
    pub read_requests: u64,
    pub read_hits: u64,
    pub read_misses: u64,
    pub write_requests: u64,
    pub write_hits: u64,
    pub write_misses: u64,
    pub flush_requests: u64,
    pub evictions: u64,
    pub invalidations: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockDeviceTelemetry {
    pub cache: BlockCacheStats,
    pub controller: Option<ControllerStats>,
    pub total_software_budget_bytes: usize,
}

#[derive(Clone, Copy)]
pub(super) struct SlotMeta {
    block: u64,
    lru_prev: u32,
    lru_next: u32,
    hash_next: u32,
    occupied: bool,
}

impl SlotMeta {
    const FREE: Self = Self {
        block: 0,
        lru_prev: NONE,
        lru_next: NONE,
        hash_next: NONE,
        occupied: false,
    };
}

struct CacheStorage {
    data: Box<[[u8; BLOCK_SIZE]]>,
    slots: Box<[SlotMeta]>,
    buckets: Box<[u32]>,
    #[cfg(test)]
    usage: Option<alloc::sync::Arc<test_hooks::SlabUsage>>,
}

impl CacheStorage {
    fn empty() -> Self {
        Self {
            data: Box::new([]),
            slots: Box::new([]),
            buckets: Box::new([]),
            #[cfg(test)]
            usage: None,
        }
    }

    fn new(capacity: usize) -> Result<Self, CacheConfigError> {
        if capacity > MAX_CACHE_BLOCKS {
            return Err(CacheConfigError::InvalidCapacity);
        }
        if capacity == 0 {
            return Ok(Self::empty());
        }
        fn slab<T: Clone>(len: usize, value: T) -> Result<Box<[T]>, CacheConfigError> {
            #[cfg(test)]
            test_hooks::before_slab_allocation()?;
            let mut entries = Vec::new();
            entries
                .try_reserve_exact(len)
                .map_err(|_| CacheConfigError::NoMemory)?;
            entries.resize(len, value);
            let slab = entries.into_boxed_slice();
            #[cfg(test)]
            test_hooks::record_allocation(core::mem::size_of_val(&*slab));
            Ok(slab)
        }
        let mut storage = Self::empty();
        #[cfg(test)]
        {
            storage.usage = Some(test_hooks::current_usage());
        }
        storage.data = slab(capacity, [0; BLOCK_SIZE])?;
        storage.slots = slab(capacity, SlotMeta::FREE)?;
        storage.buckets = slab((capacity * 2).next_power_of_two(), NONE)?;
        Ok(storage)
    }
}

#[cfg(test)]
impl Drop for CacheStorage {
    fn drop(&mut self) {
        if let Some(usage) = &self.usage {
            usage.record_release(
                core::mem::size_of_val(&*self.data)
                    + core::mem::size_of_val(&*self.slots)
                    + core::mem::size_of_val(&*self.buckets),
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod test_hooks {
    extern crate std;

    use super::CacheConfigError;
    use alloc::sync::Arc;
    use core::{
        cell::Cell,
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };

    #[derive(Default)]
    pub(super) struct SlabUsage {
        live: AtomicUsize,
        peak: AtomicUsize,
    }

    impl SlabUsage {
        pub(super) fn record_release(&self, bytes: usize) {
            self.live.fetch_sub(bytes, Relaxed);
        }
    }

    std::thread_local! {
        static USAGE: Arc<SlabUsage> = Arc::default();
        static FAIL_ON: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn current_usage() -> Arc<SlabUsage> {
        USAGE.with(Arc::clone)
    }

    pub(super) fn record_allocation(bytes: usize) {
        USAGE.with(|usage| {
            let live = usage.live.fetch_add(bytes, Relaxed) + bytes;
            usage.peak.fetch_max(live, Relaxed);
        });
    }

    pub(super) fn before_slab_allocation() -> Result<(), CacheConfigError> {
        FAIL_ON.with(|fail_on| {
            let remaining = fail_on.get();
            fail_on.set(remaining.saturating_sub(1));
            if remaining == 1 {
                return Err(CacheConfigError::NoMemory);
            }
            Ok(())
        })
    }

    pub(crate) fn fail_slab_allocation(n: usize) {
        FAIL_ON.set(n);
    }

    pub(in crate::block) fn slab_bytes() -> (usize, usize) {
        USAGE.with(|usage| (usage.live.load(Relaxed), usage.peak.load(Relaxed)))
    }
}

pub struct BlockCache<D> {
    inner: D,
    storage: CacheStorage,
    lru_head: u32,
    lru_tail: u32,
    free_head: u32,
    stats: BlockCacheStats,
}

impl<D: BlockDevice> BlockCache<D> {
    pub fn new(inner: D, capacity_blocks: usize) -> Result<Self, CacheConfigError> {
        let mut cache = Self {
            inner,
            storage: CacheStorage::new(capacity_blocks)?,
            lru_head: NONE,
            lru_tail: NONE,
            free_head: NONE,
            stats: BlockCacheStats::default(),
        };
        cache.clear_cache();
        Ok(cache)
    }

    pub fn into_inner(self) -> D {
        self.inner
    }

    pub fn inner(&self) -> &D {
        &self.inner
    }

    /// 直接修改底层设备后，调用者须清除缓存再读取。
    pub fn inner_mut(&mut self) -> &mut D {
        &mut self.inner
    }

    pub fn cache_stats(&self) -> BlockCacheStats {
        let capacity_blocks = self.storage.data.len();
        let data_budget_bytes = capacity_blocks * BLOCK_SIZE;
        let metadata_bytes = core::mem::size_of_val(&*self.storage.slots)
            + core::mem::size_of_val(&*self.storage.buckets);
        BlockCacheStats {
            enabled: capacity_blocks != 0,
            capacity_blocks,
            data_budget_bytes,
            resident_data_bytes: self.stats.resident_blocks * BLOCK_SIZE,
            metadata_bytes,
            total_cache_bytes: data_budget_bytes + metadata_bytes,
            ..self.stats
        }
    }

    pub fn telemetry(&self) -> BlockDeviceTelemetry {
        let cache = self.cache_stats();
        let controller = self.controller_stats();
        let driver_bytes = controller.map_or(0, |c| {
            c.driver_cache_bytes + c.driver_readahead_bytes + c.driver_buffer_bytes
        });
        BlockDeviceTelemetry {
            cache,
            controller,
            total_software_budget_bytes: cache.total_cache_bytes + driver_bytes,
        }
    }

    pub fn clear_cache(&mut self) {
        self.lru_head = NONE;
        self.lru_tail = NONE;
        self.free_head = NONE;
        self.stats.resident_blocks = 0;
        self.storage.buckets.fill(NONE);
        for (idx, slot) in self.storage.slots.iter_mut().enumerate().rev() {
            *slot = SlotMeta {
                hash_next: self.free_head,
                ..SlotMeta::FREE
            };
            self.free_head = idx as u32;
        }
    }

    pub fn reset_telemetry(&mut self, drop_cache: bool) {
        if drop_cache {
            self.clear_cache();
        }
        self.stats = BlockCacheStats {
            resident_blocks: self.stats.resident_blocks,
            ..BlockCacheStats::default()
        };
        self.inner.reset_controller_stats();
    }

    pub fn reconfigure(&mut self, capacity_blocks: usize) -> Result<(), CacheConfigError> {
        if capacity_blocks > MAX_CACHE_BLOCKS {
            return Err(CacheConfigError::InvalidCapacity);
        }
        if capacity_blocks != self.storage.data.len() {
            // 先腾出旧缓存占用的堆空间。分配失败时保留直通状态。
            self.storage = CacheStorage::empty();
            self.reset_telemetry(true);
            self.storage = CacheStorage::new(capacity_blocks)?;
        }
        self.reset_telemetry(true);
        Ok(())
    }

    fn bucket(&self, block: u64) -> usize {
        let mut hash = block.wrapping_add(0x9e3779b97f4a7c15);
        hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((hash ^ (hash >> 31)) as usize) & (self.storage.buckets.len() - 1)
    }

    fn find_slot(&self, block: u64) -> Option<u32> {
        if self.storage.buckets.is_empty() {
            return None;
        }
        let mut idx = self.storage.buckets[self.bucket(block)];
        while idx != NONE {
            let slot = self.storage.slots[idx as usize];
            debug_assert!(slot.occupied);
            if slot.block == block {
                return Some(idx);
            }
            idx = slot.hash_next;
        }
        None
    }

    fn unlink_lru(&mut self, idx: u32) {
        let slot = self.storage.slots[idx as usize];
        if slot.lru_prev == NONE {
            self.lru_head = slot.lru_next;
        } else {
            self.storage.slots[slot.lru_prev as usize].lru_next = slot.lru_next;
        }
        if slot.lru_next == NONE {
            self.lru_tail = slot.lru_prev;
        } else {
            self.storage.slots[slot.lru_next as usize].lru_prev = slot.lru_prev;
        }
    }

    fn link_head(&mut self, idx: u32) {
        let slot = &mut self.storage.slots[idx as usize];
        slot.lru_prev = NONE;
        slot.lru_next = self.lru_head;
        if self.lru_head == NONE {
            self.lru_tail = idx;
        } else {
            self.storage.slots[self.lru_head as usize].lru_prev = idx;
        }
        self.lru_head = idx;
    }

    fn touch(&mut self, idx: u32) {
        if idx != self.lru_head {
            self.unlink_lru(idx);
            self.link_head(idx);
        }
    }

    fn remove(&mut self, idx: u32) {
        let slot = self.storage.slots[idx as usize];
        let bucket = self.bucket(slot.block);
        let mut link = &mut self.storage.buckets[bucket];
        while *link != idx {
            link = &mut self.storage.slots[*link as usize].hash_next;
        }
        *link = slot.hash_next;
        self.unlink_lru(idx);
        self.storage.slots[idx as usize] = SlotMeta {
            hash_next: self.free_head,
            ..SlotMeta::FREE
        };
        self.free_head = idx;
        self.stats.resident_blocks -= 1;
    }

    fn insert(&mut self, block: u64, buffer: &[u8]) {
        if self.free_head == NONE {
            self.remove(self.lru_tail);
            self.stats.evictions += 1;
        }
        let idx = self.free_head;
        let bucket = self.bucket(block);
        let slot = &mut self.storage.slots[idx as usize];
        self.free_head = slot.hash_next;
        *slot = SlotMeta {
            block,
            hash_next: self.storage.buckets[bucket],
            occupied: true,
            ..SlotMeta::FREE
        };
        self.storage.buckets[bucket] = idx;
        self.storage.data[idx as usize].copy_from_slice(buffer);
        self.link_head(idx);
        self.stats.resident_blocks += 1;
    }
}

fn validate(device: &impl BlockDevice, block: u64, len: usize) -> Result<(), BlockError> {
    if len != BLOCK_SIZE {
        return Err(BlockError::InvalidBufferLength);
    }
    if block >= device.block_count() {
        return Err(BlockError::OutOfBounds);
    }
    Ok(())
}

impl<D: BlockDevice> BlockDevice for BlockCache<D> {
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        validate(&self.inner, block, buffer.len())?;
        self.stats.read_requests += 1;
        if let Some(idx) = self.find_slot(block) {
            self.stats.read_hits += 1;
            self.touch(idx);
            buffer.copy_from_slice(&self.storage.data[idx as usize]);
        } else {
            self.stats.read_misses += 1;
            self.inner.read_block(block, buffer)?;
            if !self.storage.data.is_empty() {
                self.insert(block, buffer);
            }
        }
        Ok(())
    }

    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        validate(&self.inner, block, buffer.len())?;
        self.stats.write_requests += 1;
        let existing = self.find_slot(block);
        if existing.is_some() {
            self.stats.write_hits += 1;
        } else {
            self.stats.write_misses += 1;
        }
        if let Err(err) = self.inner.write_block(block, buffer) {
            if let Some(idx) = existing {
                self.remove(idx);
                self.stats.invalidations += 1;
            }
            return Err(err);
        }
        if let Some(idx) = existing {
            self.storage.data[idx as usize].copy_from_slice(buffer);
            self.touch(idx);
        } else if !self.storage.data.is_empty() {
            self.insert(block, buffer);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.stats.flush_requests += 1;
        self.inner.flush()
    }

    fn controller_stats(&self) -> Option<ControllerStats> {
        self.inner.controller_stats()
    }

    fn reset_controller_stats(&mut self) {
        self.inner.reset_controller_stats();
    }
}

pub struct CountingBlockDevice<D> {
    inner: D,
    stats: ControllerStats,
}

impl<D: BlockDevice> CountingBlockDevice<D> {
    pub fn new(inner: D) -> Self {
        Self {
            inner,
            stats: ControllerStats::default(),
        }
    }

    pub fn stats(&self) -> ControllerStats {
        self.stats
    }

    pub fn inner_mut(&mut self) -> &mut D {
        &mut self.inner
    }
}

fn submitted(result: Result<(), BlockError>) -> bool {
    !matches!(
        result,
        Err(BlockError::Unsupported
            | BlockError::InvalidBufferLength
            | BlockError::OutOfBounds
            | BlockError::InvalidCapacity)
    )
}

impl<D: BlockDevice> BlockDevice for CountingBlockDevice<D> {
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        validate(&self.inner, block, buffer.len())?;
        let result = self.inner.read_block(block, buffer);
        self.stats.read_submissions += u64::from(submitted(result));
        self.stats.read_bytes += u64::from(result.is_ok()) * BLOCK_SIZE as u64;
        self.stats.failures += u64::from(result == Err(BlockError::Io));
        result
    }

    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        validate(&self.inner, block, buffer.len())?;
        let result = self.inner.write_block(block, buffer);
        self.stats.write_submissions += u64::from(submitted(result));
        self.stats.write_bytes += u64::from(result.is_ok()) * BLOCK_SIZE as u64;
        self.stats.failures += u64::from(result == Err(BlockError::Io));
        result
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        let result = self.inner.flush();
        self.stats.flush_submissions += u64::from(submitted(result));
        self.stats.failures += u64::from(result == Err(BlockError::Io));
        result
    }

    fn controller_stats(&self) -> Option<ControllerStats> {
        Some(self.stats())
    }

    fn reset_controller_stats(&mut self) {
        self.stats = ControllerStats::default();
    }
}
