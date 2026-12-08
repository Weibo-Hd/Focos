use super::{
    ArcBlockDevice, BLOCK_SIZE, BlockCache, BlockCacheStats, BlockDevice, BlockError,
    CacheConfigError, ControllerStats, CountingBlockDevice, MAX_CACHE_BLOCKS, MemoryDisk,
    MutexBlockDevice, PartitionBlockDevice, SharedBlockDevice, SparseBlockDevice,
    cache::{SlotMeta, test_hooks::slab_bytes},
    fail_slab_allocation, probe_mbr_partition,
};
use alloc::sync::Arc;

#[test]
fn preserves_existing_data_and_byte_order() {
    let original: [u8; BLOCK_SIZE] = core::array::from_fn(|i| (i ^ (i >> 8)) as u8);
    let replacement: [u8; BLOCK_SIZE] = core::array::from_fn(|i| (i.wrapping_mul(17) >> 1) as u8);
    let mut storage = original;
    let mut disk = MemoryDisk::new(&mut storage).unwrap();
    let mut buffer = [0; BLOCK_SIZE];
    disk.read_block(0, &mut buffer).unwrap();
    assert_eq!(buffer, original);
    disk.write_block(0, &replacement).unwrap();
    disk.read_block(0, &mut buffer).unwrap();
    assert_eq!(buffer, replacement);
}

#[test]
fn writes_first_and_last_blocks_without_changing_neighbors() {
    let mut storage = [0x33; BLOCK_SIZE * 3];
    let mut disk = MemoryDisk::new(&mut storage).unwrap();
    let device: &mut dyn BlockDevice = &mut disk;
    assert_eq!(device.block_count(), 3);
    device.write_block(0, &[0x11; BLOCK_SIZE]).unwrap();
    device.write_block(2, &[0x22; BLOCK_SIZE]).unwrap();
    let mut buffer = [0; BLOCK_SIZE];
    for (block, expected) in [(0, 0x11), (1, 0x33), (2, 0x22)] {
        device.read_block(block, &mut buffer).unwrap();
        assert_eq!(buffer, [expected; BLOCK_SIZE]);
    }
}

#[test]
fn rejects_out_of_bounds_and_huge_indices_without_changes() {
    let mut storage = [0x33; BLOCK_SIZE * 2];
    {
        let mut disk = MemoryDisk::new(&mut storage).unwrap();
        for block in [2, u64::MAX] {
            let mut buffer = [0x77; BLOCK_SIZE];
            assert_eq!(
                disk.read_block(block, &mut buffer),
                Err(BlockError::OutOfBounds)
            );
            assert_eq!(buffer, [0x77; BLOCK_SIZE]);
            assert_eq!(
                disk.write_block(block, &[0x99; BLOCK_SIZE]),
                Err(BlockError::OutOfBounds)
            );
        }
    }
    assert_eq!(storage, [0x33; BLOCK_SIZE * 2]);
}

#[test]
fn rejects_short_long_and_empty_buffers_without_changes() {
    let mut storage = [0x33; BLOCK_SIZE];
    {
        let mut disk = MemoryDisk::new(&mut storage).unwrap();
        for length in [0, BLOCK_SIZE - 1, BLOCK_SIZE + 1] {
            let mut buffer = [0x77; BLOCK_SIZE + 1];
            assert_eq!(
                disk.read_block(0, &mut buffer[..length]),
                Err(BlockError::InvalidBufferLength)
            );
            assert_eq!(buffer, [0x77; BLOCK_SIZE + 1]);
            assert_eq!(
                disk.write_block(0, &buffer[..length]),
                Err(BlockError::InvalidBufferLength)
            );
        }
        assert_eq!(
            disk.write_block(u64::MAX, &[]),
            Err(BlockError::InvalidBufferLength)
        );
    }
    assert_eq!(storage, [0x33; BLOCK_SIZE]);
}

#[test]
fn rejects_unaligned_capacity_without_modifying_storage() {
    for length in [1, BLOCK_SIZE - 1, BLOCK_SIZE + 1] {
        let mut storage = [0x33; BLOCK_SIZE + 1];
        assert!(matches!(
            MemoryDisk::new(&mut storage[..length]),
            Err(BlockError::InvalidCapacity)
        ));
        assert_eq!(storage, [0x33; BLOCK_SIZE + 1]);
    }
}

#[test]
fn empty_disk_has_no_valid_blocks() {
    let mut storage = [];
    let mut disk = MemoryDisk::new(&mut storage).unwrap();
    assert_eq!(disk.block_count(), 0);
    let mut buffer = [0x77; BLOCK_SIZE];
    assert_eq!(
        disk.read_block(0, &mut buffer),
        Err(BlockError::OutOfBounds)
    );
    assert_eq!(buffer, [0x77; BLOCK_SIZE]);
    assert_eq!(disk.write_block(0, &buffer), Err(BlockError::OutOfBounds));
    assert_eq!(disk.flush(), Ok(()));
}

#[test]
fn memory_flush_preserves_data_and_releasing_disk_returns_storage() {
    let mut storage = [0x33; BLOCK_SIZE];
    {
        let mut disk = MemoryDisk::new(&mut storage).unwrap();
        disk.write_block(0, &[0x55; BLOCK_SIZE]).unwrap();
        disk.flush().unwrap();
        let mut buffer = [0; BLOCK_SIZE];
        disk.read_block(0, &mut buffer).unwrap();
        assert_eq!(buffer, [0x55; BLOCK_SIZE]);
    }
    assert_eq!(storage, [0x55; BLOCK_SIZE]);
}

/// 仅提供读写，刻意不覆盖默认 flush。
struct NoSyncDisk<'a>(MemoryDisk<'a>);

impl BlockDevice for NoSyncDisk<'_> {
    fn block_count(&self) -> u64 {
        self.0.block_count()
    }
    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_block(block, buffer)
    }
    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        self.0.write_block(block, buffer)
    }
}

#[test]
fn unsupported_sync_reaches_caller() {
    let mut storage = [0; BLOCK_SIZE];
    let mut disk = NoSyncDisk(MemoryDisk::new(&mut storage).unwrap());
    let device: &mut dyn BlockDevice = &mut disk;
    device.write_block(0, &[0x55; BLOCK_SIZE]).unwrap();
    assert_eq!(device.flush(), Err(BlockError::Unsupported));
}

/// 故障只用于验证接口调用者能观察到错误，不模拟真实硬件持久化。
struct FaultDisk<'a> {
    inner: MemoryDisk<'a>,
    fail_read: bool,
    fail_write: bool,
    fail_sync: bool,
}

impl BlockDevice for FaultDisk<'_> {
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }
    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        if self.fail_read {
            return Err(BlockError::Io);
        }
        self.inner.read_block(block, buffer)
    }
    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if self.fail_write {
            return Err(BlockError::Io);
        }
        self.inner.write_block(block, buffer)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        if self.fail_sync {
            return Err(BlockError::Io);
        }
        self.inner.flush()
    }
}

#[test]
fn read_and_write_failures_reach_caller() {
    let mut storage = [0x33; BLOCK_SIZE];
    let mut disk = FaultDisk {
        inner: MemoryDisk::new(&mut storage).unwrap(),
        fail_read: true,
        fail_write: true,
        fail_sync: false,
    };
    let device: &mut dyn BlockDevice = &mut disk;
    let mut buffer = [0x77; BLOCK_SIZE];
    assert_eq!(device.read_block(0, &mut buffer), Err(BlockError::Io));
    assert_eq!(buffer, [0x77; BLOCK_SIZE]);
    assert_eq!(
        device.write_block(0, &[0x55; BLOCK_SIZE]),
        Err(BlockError::Io)
    );
    disk.fail_read = false;
    disk.read_block(0, &mut buffer).unwrap();
    assert_eq!(buffer, [0x33; BLOCK_SIZE]);
}

#[test]
fn failed_sync_reaches_caller_and_can_be_retried() {
    let mut storage = [0; BLOCK_SIZE];
    let mut disk = FaultDisk {
        inner: MemoryDisk::new(&mut storage).unwrap(),
        fail_read: false,
        fail_write: false,
        fail_sync: true,
    };
    let device: &mut dyn BlockDevice = &mut disk;
    device.write_block(0, &[0x55; BLOCK_SIZE]).unwrap();
    assert_eq!(device.flush(), Err(BlockError::Io));
    disk.fail_sync = false;
    let device: &mut dyn BlockDevice = &mut disk;
    device.flush().unwrap();
    let mut buffer = [0; BLOCK_SIZE];
    device.read_block(0, &mut buffer).unwrap();
    assert_eq!(buffer, [0x55; BLOCK_SIZE]);
}

#[test]
fn sparse_and_partition_block_devices_enforce_bounds_and_sharing() {
    let mut sparse = SparseBlockDevice::new(64, 2);
    let mut sector = [0u8; BLOCK_SIZE];
    sector[0] = 0xAA;
    sparse.write_block(10, &sector).unwrap();
    sparse.write_block(20, &[0xBB; BLOCK_SIZE]).unwrap();
    assert_eq!(sparse.resident_blocks(), 2);
    assert_eq!(
        sparse.write_block(30, &[0xCC; BLOCK_SIZE]),
        Err(BlockError::Io)
    );
    // 写全零块会回收驻留槽位，允许写入新块 30；再释放块 20 以腾出 MBR 槽位。
    sparse.write_block(10, &[0u8; BLOCK_SIZE]).unwrap();
    assert_eq!(sparse.resident_blocks(), 1);
    sparse.write_block(30, &[0xCC; BLOCK_SIZE]).unwrap();
    sparse.write_block(20, &[0u8; BLOCK_SIZE]).unwrap();

    // 构造 MBR 第 2 分区（下标 1）：LBA 10..20。
    let mut mbr = [0u8; BLOCK_SIZE];
    mbr[510..512].copy_from_slice(&[0x55, 0xAA]);
    let entry = 446 + 16;
    mbr[entry + 4] = 0x0c; // FAT32 LBA
    mbr[entry + 8..entry + 12].copy_from_slice(&10u32.to_le_bytes());
    mbr[entry + 12..entry + 16].copy_from_slice(&10u32.to_le_bytes());
    sparse.write_block(0, &mbr).unwrap();

    let shared: Arc<dyn SharedBlockDevice> = Arc::new(MutexBlockDevice::new(sparse, false));
    assert!(probe_mbr_partition(&shared, 0).unwrap().is_none());
    let part = probe_mbr_partition(&shared, 1).unwrap().unwrap();
    assert_eq!(part.block_count(), 10);
    let mut adapter = ArcBlockDevice(part.clone());
    let mut buf = [0u8; BLOCK_SIZE];
    adapter.read_block(9, &mut buf).unwrap();
    assert_eq!(buf, [0u8; BLOCK_SIZE]);
    assert_eq!(
        adapter.read_block(10, &mut buf),
        Err(BlockError::OutOfBounds)
    );
    assert!(PartitionBlockDevice::new(shared, 60, 10).is_err());

    // 单分区 MBR（仅第 1 分区 part_index=0 有效）应返回 None on 1、Some on 0。
    let mut single_mbr = [0u8; BLOCK_SIZE];
    single_mbr[510..512].copy_from_slice(&[0x55, 0xAA]);
    single_mbr[446 + 4] = 0x0c;
    single_mbr[446 + 8..446 + 12].copy_from_slice(&4u32.to_le_bytes());
    single_mbr[446 + 12..446 + 16].copy_from_slice(&12u32.to_le_bytes());
    let mut single_disk = SparseBlockDevice::new(32, 4);
    single_disk.write_block(0, &single_mbr).unwrap();
    let single_shared: Arc<dyn SharedBlockDevice> =
        Arc::new(MutexBlockDevice::new(single_disk, false));
    assert!(probe_mbr_partition(&single_shared, 1).unwrap().is_none());
    assert_eq!(
        probe_mbr_partition(&single_shared, 0)
            .unwrap()
            .unwrap()
            .block_count(),
        12
    );
}

#[test]
fn block_cache_b0_and_b1_preserve_hal001_error_priority_and_zero_stats_on_invalid_args() {
    for capacity in [0, 2] {
        let mut cache = BlockCache::new(
            CountingBlockDevice::new(SparseBlockDevice::new(2, 2)),
            capacity,
        )
        .unwrap();
        let before = cache.telemetry();
        let mut buf = [0x77; BLOCK_SIZE + 1];
        for len in [0, BLOCK_SIZE - 1, BLOCK_SIZE + 1] {
            for block in [0, u64::MAX] {
                assert_eq!(
                    cache.read_block(block, &mut buf[..len]),
                    Err(BlockError::InvalidBufferLength)
                );
                assert_eq!(
                    cache.write_block(block, &buf[..len]),
                    Err(BlockError::InvalidBufferLength)
                );
            }
        }
        assert_eq!(
            cache.read_block(2, &mut buf[..BLOCK_SIZE]),
            Err(BlockError::OutOfBounds)
        );
        assert_eq!(
            cache.write_block(2, &buf[..BLOCK_SIZE]),
            Err(BlockError::OutOfBounds)
        );
        assert_eq!(buf, [0x77; BLOCK_SIZE + 1]);
        assert_eq!(cache.telemetry(), before);
        assert_eq!(cache.controller_stats(), Some(ControllerStats::default()));
    }

    assert!(matches!(
        BlockCache::new(SparseBlockDevice::new(1, 1), MAX_CACHE_BLOCKS + 1),
        Err(CacheConfigError::InvalidCapacity)
    ));
}

#[test]
fn block_cache_lru_eviction_hit_miss_and_memory_budget_invariants() {
    for capacity in [0, 2, 3] {
        let mut disk = SparseBlockDevice::new(4, 4);
        for block in 0..4 {
            disk.write_block(block, &[block as u8; BLOCK_SIZE]).unwrap();
        }
        let mut cache = BlockCache::new(CountingBlockDevice::new(disk), capacity).unwrap();
        let mut buf = [0xff; BLOCK_SIZE];
        for block in [0, 1, 0, 2, 0, 1] {
            cache.read_block(block, &mut buf).unwrap();
            assert_eq!(buf, [block as u8; BLOCK_SIZE]);
        }
        let telemetry = cache.telemetry();
        let stats = telemetry.cache;
        let ctrl = telemetry.controller.unwrap();
        let (hits, evictions, buckets) = match capacity {
            0 => (0, 0, 0),
            2 => (2, 2, 4),
            3 => (3, 0, 8),
            _ => unreachable!(),
        };
        assert_eq!(stats.enabled, capacity > 0);
        assert_eq!(stats.resident_blocks, capacity);
        assert_eq!(stats.read_hits, hits);
        assert_eq!(stats.evictions, evictions);
        assert_eq!(stats.read_requests, 6);
        assert_eq!(stats.read_requests, stats.read_hits + stats.read_misses);
        assert_eq!(ctrl.read_submissions, stats.read_misses);
        assert_eq!(ctrl.read_bytes, stats.read_misses * BLOCK_SIZE as u64);
        assert_eq!(stats.data_budget_bytes, capacity * BLOCK_SIZE);
        assert_eq!(stats.resident_data_bytes, capacity * BLOCK_SIZE);
        assert_eq!(
            stats.metadata_bytes,
            capacity * core::mem::size_of::<super::cache::SlotMeta>()
                + buckets * core::mem::size_of::<u32>()
        );
        assert_eq!(
            stats.total_cache_bytes,
            stats.data_budget_bytes + stats.metadata_bytes
        );
        assert_eq!(
            telemetry.total_software_budget_bytes,
            stats.total_cache_bytes
        );
    }
}

#[test]
fn block_cache_write_through_coherence_and_write_failure_invalidation() {
    struct PartialWriteDisk<'a>(FaultDisk<'a>);
    impl BlockDevice for PartialWriteDisk<'_> {
        fn block_count(&self) -> u64 {
            self.0.block_count()
        }

        fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            if self.0.fail_read {
                buffer[0] = 0xff;
            }
            self.0.read_block(block, buffer)
        }

        fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
            if self.0.fail_write {
                let mut partial = [0; BLOCK_SIZE];
                self.0.inner.read_block(block, &mut partial)?;
                partial[0] = buffer[0];
                self.0.inner.write_block(block, &partial)?;
            }
            self.0.write_block(block, buffer)
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            self.0.flush()
        }
    }

    let mut storage = [0; BLOCK_SIZE * 3];
    let fault = PartialWriteDisk(FaultDisk {
        inner: MemoryDisk::new(&mut storage).unwrap(),
        fail_read: false,
        fail_write: false,
        fail_sync: false,
    });
    let mut cache = BlockCache::new(CountingBlockDevice::new(fault), 2).unwrap();
    cache.write_block(0, &[0x11; BLOCK_SIZE]).unwrap();
    cache.write_block(1, &[0x33; BLOCK_SIZE]).unwrap();
    let mut buf = [0; BLOCK_SIZE];
    cache
        .inner_mut()
        .inner_mut()
        .0
        .inner
        .read_block(0, &mut buf)
        .unwrap();
    assert_eq!(buf, [0x11; BLOCK_SIZE]);

    cache.inner_mut().inner_mut().0.fail_read = true;
    assert_eq!(cache.read_block(2, &mut buf), Err(BlockError::Io));
    assert_eq!(cache.cache_stats().resident_blocks, 2);
    assert_eq!(cache.cache_stats().evictions, 0);
    cache.read_block(0, &mut buf).unwrap();
    assert_eq!(buf, [0x11; BLOCK_SIZE]);
    cache.read_block(1, &mut buf).unwrap();
    assert_eq!(buf, [0x33; BLOCK_SIZE]);
    cache.inner_mut().inner_mut().0.fail_read = false;
    cache.read_block(2, &mut buf).unwrap();
    assert_eq!(buf, [0; BLOCK_SIZE]);
    assert_eq!(cache.cache_stats().evictions, 1);

    cache.read_block(0, &mut buf).unwrap();
    cache.inner_mut().inner_mut().0.fail_write = true;
    assert_eq!(
        cache.write_block(0, &[0x22; BLOCK_SIZE]),
        Err(BlockError::Io)
    );
    assert_eq!(cache.cache_stats().invalidations, 1);
    assert_eq!(cache.cache_stats().resident_blocks, 1);
    cache.inner_mut().inner_mut().0.fail_write = false;
    cache.read_block(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0x22);
    assert_eq!(buf[1..], [0x11; BLOCK_SIZE - 1]);
    cache.write_block(0, &[0x44; BLOCK_SIZE]).unwrap();
    cache.read_block(0, &mut buf).unwrap();
    assert_eq!(buf, [0x44; BLOCK_SIZE]);

    cache.inner_mut().inner_mut().0.fail_sync = true;
    assert_eq!(cache.flush(), Err(BlockError::Io));
    cache.inner_mut().inner_mut().0.fail_sync = false;
    cache.flush().unwrap();
    let controller = cache.controller_stats().unwrap();
    assert_eq!(controller.failures, 3);
    assert_eq!(controller.flush_submissions, 2);
    assert_eq!(controller.write_submissions, 4);
    assert_eq!(controller.write_bytes, 3 * BLOCK_SIZE as u64);
    assert_eq!(cache.cache_stats().write_hits, 2);

    let mut storage = [0; BLOCK_SIZE];
    let no_sync = NoSyncDisk(MemoryDisk::new(&mut storage).unwrap());
    let mut cache = BlockCache::new(CountingBlockDevice::new(no_sync), 0).unwrap();
    assert_eq!(cache.flush(), Err(BlockError::Unsupported));
    assert_eq!(cache.cache_stats().flush_requests, 1);
    assert_eq!(cache.controller_stats(), Some(ControllerStats::default()));
}

#[test]
fn block_cache_reconfigure_and_reset_telemetry_cold_vs_warm() {
    let mut cache =
        BlockCache::new(CountingBlockDevice::new(SparseBlockDevice::new(4, 4)), 2).unwrap();
    let mut buf = [0; BLOCK_SIZE];
    cache.read_block(0, &mut buf).unwrap();
    cache.read_block(0, &mut buf).unwrap();
    let before = cache.telemetry();
    assert_eq!(before.cache.capacity_blocks, 2);
    assert_eq!(before.cache.resident_blocks, 1);
    assert_eq!(before.cache.read_hits, 1);
    assert_eq!(
        cache.reconfigure(MAX_CACHE_BLOCKS + 1),
        Err(CacheConfigError::InvalidCapacity)
    );
    assert_eq!(cache.telemetry(), before);
    cache.read_block(0, &mut buf).unwrap();
    assert_eq!(cache.cache_stats().read_hits, before.cache.read_hits + 1);
    cache.reset_telemetry(false);
    assert_eq!(cache.cache_stats().resident_blocks, 1);
    cache.read_block(0, &mut buf).unwrap();
    assert_eq!(cache.cache_stats().read_hits, 1);
    assert_eq!(cache.controller_stats(), Some(ControllerStats::default()));
    cache.reset_telemetry(true);
    assert_eq!(cache.cache_stats().resident_blocks, 0);
    cache.read_block(0, &mut buf).unwrap();
    assert_eq!(cache.cache_stats().read_misses, 1);
    assert_eq!(cache.controller_stats().unwrap().read_submissions, 1);
    cache.reconfigure(2).unwrap();
    assert_eq!(cache.cache_stats().resident_blocks, 0);
    assert_eq!(cache.cache_stats().read_requests, 0);
    assert_eq!(cache.controller_stats(), Some(ControllerStats::default()));
    cache.reconfigure(0).unwrap();
    assert_eq!(cache.cache_stats(), BlockCacheStats::default());
    cache.read_block(0, &mut buf).unwrap();
    cache.read_block(0, &mut buf).unwrap();
    assert_eq!(cache.cache_stats().read_misses, 2);
    cache.reconfigure(4).unwrap();
    cache.read_block(0, &mut buf).unwrap();
    assert_eq!(cache.cache_stats().resident_blocks, 1);
    assert_eq!(cache.cache_stats().read_misses, 1);
}

#[test]
fn block_cache_reconfigure_keeps_peak_slab_bytes_within_one_large_cache() {
    let expected_bytes = |capacity: usize| {
        capacity * (BLOCK_SIZE + size_of::<SlotMeta>())
            + (capacity * 2).next_power_of_two() * size_of::<u32>()
    };
    let mut cache = BlockCache::new(SparseBlockDevice::new(1, 1), 16_384).unwrap();
    assert_eq!(slab_bytes().0, expected_bytes(16_384));
    for capacity in [16_383, 8_193, 16_384] {
        cache.reconfigure(capacity).unwrap();
        assert_eq!(cache.cache_stats().capacity_blocks, capacity);
        assert_eq!(slab_bytes().0, expected_bytes(capacity));
    }
    drop(cache);
    let (live, peak) = slab_bytes();
    assert_eq!(live, 0);
    assert_eq!(peak, expected_bytes(16_384));
    assert!(peak < 2 * expected_bytes(8_193));
}

#[test]
fn block_cache_reconfigure_oom_releases_each_partial_allocation_and_bypasses() {
    for slab in 1..=3 {
        let mut cache =
            BlockCache::new(CountingBlockDevice::new(SparseBlockDevice::new(1, 1)), 2).unwrap();
        let mut buf = [0; BLOCK_SIZE];
        cache.read_block(0, &mut buf).unwrap();
        assert_eq!(cache.cache_stats().resident_blocks, 1);

        fail_slab_allocation(slab);
        assert_eq!(cache.reconfigure(4), Err(CacheConfigError::NoMemory));
        assert_eq!(slab_bytes().0, 0);
        assert_eq!(cache.cache_stats(), BlockCacheStats::default());
        assert_eq!(cache.controller_stats(), Some(ControllerStats::default()));

        cache.read_block(0, &mut buf).unwrap();
        assert_eq!(buf, [0; BLOCK_SIZE]);
        cache.write_block(0, &[0x55; BLOCK_SIZE]).unwrap();
        cache.flush().unwrap();
        cache.read_block(0, &mut buf).unwrap();
        assert_eq!(buf, [0x55; BLOCK_SIZE]);
        assert_eq!(cache.cache_stats().resident_blocks, 0);
        let controller = cache.controller_stats().unwrap();
        assert_eq!(controller.read_submissions, 2);
        assert_eq!(controller.write_submissions, 1);
        assert_eq!(controller.flush_submissions, 1);

        cache.reconfigure(4).unwrap();
        cache.read_block(0, &mut buf).unwrap();
        assert_eq!(cache.cache_stats().resident_blocks, 1);
    }
}

#[test]
fn fat32_over_block_cache_reduces_submissions_and_exhibits_cyclic_thrashing_below_fat_chain() {
    use crate::fs::Fat32Fs;

    const FAT_CHAIN_SECTORS: usize = 4;
    const REQUESTS: usize = 16;
    // The formatted volume uses one sector per cluster. Clusters 3..=402
    // span four FAT sectors (128 entries each). Every pread walks the chain.
    let payload: alloc::vec::Vec<_> = (0..400 * BLOCK_SIZE)
        .map(|i| (i ^ (i >> 9)) as u8)
        .collect();
    let disk = SparseBlockDevice::new(67_072, 1_024);
    let mut cache =
        Fat32Fs::format(BlockCache::new(CountingBlockDevice::new(disk), 0).unwrap()).unwrap();
    {
        let mut fs = Fat32Fs::mount(&mut cache).unwrap();
        let file = fs
            .create_file(fs.root_inode(), "corpus.bin", 0o644)
            .unwrap();
        assert_eq!(fs.write_at(file.ino, 0, &payload).unwrap(), payload.len());
        fs.sync().unwrap();
    }

    let mut run = |capacity, requests| {
        cache.reconfigure(capacity).unwrap();
        {
            let mut fs = Fat32Fs::mount_readonly(&mut cache).unwrap();
            let file = fs.lookup(fs.root_inode(), "corpus.bin").unwrap().unwrap();
            assert_eq!(file.size, payload.len() as u64);
            let offset = 389 * BLOCK_SIZE;
            let mut buf = [0; BLOCK_SIZE];
            for _ in 0..requests {
                assert_eq!(
                    fs.read_at(file.ino, offset as u64, &mut buf).unwrap(),
                    BLOCK_SIZE
                );
                assert_eq!(buf, payload[offset..offset + BLOCK_SIZE]);
            }
        }
        let telemetry = cache.telemetry();
        (
            telemetry.cache.read_hits,
            telemetry.controller.unwrap().read_submissions,
        )
    };
    let mut measure = |capacity| {
        // Exclude mount, lookup, and the first request so the baseline
        // measures the repeating FAT and data sector sequence.
        let setup = run(capacity, 1);
        let total = run(capacity, REQUESTS + 1);
        (total.0 - setup.0, total.1 - setup.1)
    };
    let bypass = measure(0);
    assert_eq!(bypass, (0, ((FAT_CHAIN_SECTORS + 1) * REQUESTS) as u64));
    for capacity in 1..FAT_CHAIN_SECTORS {
        assert_eq!(measure(capacity), bypass);
    }
    let large = measure(FAT_CHAIN_SECTORS + 1);
    assert!(large.0 > 0);
    assert!(large.1 <= (FAT_CHAIN_SECTORS + 1) as u64);
    assert!(large.1 * 10 < bypass.1);
}
