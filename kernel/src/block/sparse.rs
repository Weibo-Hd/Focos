//! 共享块设备包装、MBR 分区切片与稀疏内存块设备（架构无关，无 unsafe）。

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use super::{
    BLOCK_SIZE, BlockCache, BlockDevice, BlockDeviceTelemetry, BlockError, CacheConfigError,
    ControllerStats,
};

/// 线程安全的共享块设备接口，供 `/dev` 块节点与挂载文件系统共用。
pub trait SharedBlockDevice: Send + Sync {
    fn read_only(&self) -> bool;
    fn block_count(&self) -> u64;
    fn read_block(&self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError>;
    fn write_block(&self, block: u64, buffer: &[u8]) -> Result<(), BlockError>;
    fn flush(&self) -> Result<(), BlockError>;

    fn telemetry(&self) -> Option<BlockDeviceTelemetry> {
        None
    }

    fn configure_cache(&self, _capacity_blocks: usize) -> Result<(), CacheConfigError> {
        Err(CacheConfigError::Unsupported)
    }

    fn reset_controller_stats(&self) {}

    fn reset_telemetry(&self, _drop_cache: bool) -> Result<(), BlockError> {
        Err(BlockError::Unsupported)
    }
}

/// 用互斥锁包装任意独占 `BlockDevice`，支持跨 `/dev` 与 `mount`/`umount` 复用。
pub struct MutexBlockDevice<D> {
    read_only: bool,
    inner: Mutex<D>,
}

impl<D: BlockDevice + Send> MutexBlockDevice<D> {
    pub fn new(device: D, read_only: bool) -> Self {
        Self {
            read_only,
            inner: Mutex::new(device),
        }
    }
}

impl<D: BlockDevice + Send> SharedBlockDevice for MutexBlockDevice<D> {
    fn read_only(&self) -> bool {
        self.read_only
    }

    fn block_count(&self) -> u64 {
        self.inner.lock().block_count()
    }

    fn read_block(&self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.inner.lock().read_block(block, buffer)
    }

    fn write_block(&self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::Io);
        }
        self.inner.lock().write_block(block, buffer)
    }

    fn flush(&self) -> Result<(), BlockError> {
        self.inner.lock().flush()
    }
}

pub struct CachedBlockDevice<D> {
    read_only: bool,
    inner: Mutex<BlockCache<D>>,
}

impl<D: BlockDevice + Send> CachedBlockDevice<D> {
    pub fn new(
        device: D,
        read_only: bool,
        capacity_blocks: usize,
    ) -> Result<Self, CacheConfigError> {
        Ok(Self {
            read_only,
            inner: Mutex::new(BlockCache::new(device, capacity_blocks)?),
        })
    }
}

impl<D: BlockDevice + Send> SharedBlockDevice for CachedBlockDevice<D> {
    fn read_only(&self) -> bool {
        self.read_only
    }

    fn block_count(&self) -> u64 {
        self.inner.lock().block_count()
    }

    fn read_block(&self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.inner.lock().read_block(block, buffer)
    }

    fn write_block(&self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::Io);
        }
        self.inner.lock().write_block(block, buffer)
    }

    fn flush(&self) -> Result<(), BlockError> {
        self.inner.lock().flush()
    }

    fn telemetry(&self) -> Option<BlockDeviceTelemetry> {
        Some(self.inner.lock().telemetry())
    }

    fn configure_cache(&self, capacity_blocks: usize) -> Result<(), CacheConfigError> {
        self.inner.lock().reconfigure(capacity_blocks)
    }

    fn reset_controller_stats(&self) {
        self.inner.lock().reset_controller_stats();
    }

    fn reset_telemetry(&self, drop_cache: bool) -> Result<(), BlockError> {
        self.inner.lock().reset_telemetry(drop_cache);
        Ok(())
    }
}

/// 将 `Arc<dyn SharedBlockDevice>` 适配为独占所有权的 `BlockDevice` 传给文件系统后端。
#[derive(Clone)]
pub struct ArcBlockDevice(pub Arc<dyn SharedBlockDevice>);

impl BlockDevice for ArcBlockDevice {
    fn block_count(&self) -> u64 {
        self.0.block_count()
    }

    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_block(block, buffer)
    }

    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        self.0.write_block(block, buffer)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.0.flush()
    }

    fn controller_stats(&self) -> Option<ControllerStats> {
        self.0.telemetry().and_then(|stats| stats.controller)
    }

    fn reset_controller_stats(&mut self) {
        self.0.reset_controller_stats();
    }
}

/// 提供只读视图，保留底层设备的缓存管理接口。
pub struct ReadOnlySharedBlockDevice(pub Arc<dyn SharedBlockDevice>);

impl SharedBlockDevice for ReadOnlySharedBlockDevice {
    fn read_only(&self) -> bool {
        true
    }

    fn block_count(&self) -> u64 {
        self.0.block_count()
    }

    fn read_block(&self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_block(block, buffer)
    }

    fn write_block(&self, _block: u64, _buffer: &[u8]) -> Result<(), BlockError> {
        Err(BlockError::Io)
    }

    fn flush(&self) -> Result<(), BlockError> {
        self.0.flush()
    }

    fn telemetry(&self) -> Option<BlockDeviceTelemetry> {
        self.0.telemetry()
    }

    fn configure_cache(&self, capacity_blocks: usize) -> Result<(), CacheConfigError> {
        self.0.configure_cache(capacity_blocks)
    }

    fn reset_controller_stats(&self) {
        self.0.reset_controller_stats();
    }

    fn reset_telemetry(&self, drop_cache: bool) -> Result<(), BlockError> {
        self.0.reset_telemetry(drop_cache)
    }
}

/// 基于起始扇区与扇区数的块设备分区切片。
pub struct PartitionBlockDevice {
    inner: Arc<dyn SharedBlockDevice>,
    start_block: u64,
    block_count: u64,
}

impl PartitionBlockDevice {
    pub fn new(
        inner: Arc<dyn SharedBlockDevice>,
        start_block: u64,
        block_count: u64,
    ) -> Result<Self, BlockError> {
        let end = start_block
            .checked_add(block_count)
            .ok_or(BlockError::InvalidCapacity)?;
        if end > inner.block_count() {
            return Err(BlockError::InvalidCapacity);
        }
        Ok(Self {
            inner,
            start_block,
            block_count,
        })
    }
}

impl SharedBlockDevice for PartitionBlockDevice {
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn read_block(&self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        if block >= self.block_count {
            return Err(BlockError::OutOfBounds);
        }
        self.inner.read_block(self.start_block + block, buffer)
    }

    fn write_block(&self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        if block >= self.block_count {
            return Err(BlockError::OutOfBounds);
        }
        self.inner.write_block(self.start_block + block, buffer)
    }

    fn flush(&self) -> Result<(), BlockError> {
        self.inner.flush()
    }

    fn telemetry(&self) -> Option<BlockDeviceTelemetry> {
        self.inner.telemetry()
    }

    fn configure_cache(&self, capacity_blocks: usize) -> Result<(), CacheConfigError> {
        self.inner.configure_cache(capacity_blocks)
    }

    fn reset_controller_stats(&self) {
        self.inner.reset_controller_stats();
    }

    fn reset_telemetry(&self, drop_cache: bool) -> Result<(), BlockError> {
        self.inner.reset_telemetry(drop_cache)
    }
}

/// 探测第 `part_index`（0..4）个 MBR 分区表项；若 0 号扇区是无分区 FAT32 BPB 或无效分区则返回 `Ok(None)`。
pub fn probe_mbr_partition(
    dev: &Arc<dyn SharedBlockDevice>,
    part_index: usize,
) -> Result<Option<Arc<dyn SharedBlockDevice>>, BlockError> {
    if part_index >= 4 || dev.block_count() < 2 {
        return Ok(None);
    }
    let mut mbr = [0u8; BLOCK_SIZE];
    dev.read_block(0, &mut mbr)?;
    if mbr[510..512] != [0x55, 0xAA] {
        return Ok(None);
    }
    // 无分区表的裸 FAT32 卷在 0 号扇区也带 0x55AA 与 "FAT32   " 标识。
    if &mbr[82..90] == b"FAT32   " {
        return Ok(None);
    }
    let entry_off = 446 + part_index * 16;
    let part_type = mbr[entry_off + 4];
    let lba_start = u64::from(u32::from_le_bytes([
        mbr[entry_off + 8],
        mbr[entry_off + 9],
        mbr[entry_off + 10],
        mbr[entry_off + 11],
    ]));
    let sectors = u64::from(u32::from_le_bytes([
        mbr[entry_off + 12],
        mbr[entry_off + 13],
        mbr[entry_off + 14],
        mbr[entry_off + 15],
    ]));
    if part_type == 0 || lba_start == 0 || sectors == 0 {
        return Ok(None);
    }
    let Some(end) = lba_start.checked_add(sectors) else {
        return Ok(None);
    };
    if end > dev.block_count() {
        return Ok(None);
    }
    Ok(Some(Arc::new(PartitionBlockDevice::new(
        dev.clone(),
        lba_start,
        sectors,
    )?)))
}

/// 按需分配非零扇区的稀疏内存块设备，在有限内核堆下支持标准 FAT32 最小卷容量。
pub struct SparseBlockDevice {
    total_blocks: u64,
    max_resident_blocks: usize,
    blocks: BTreeMap<u64, Box<[u8; BLOCK_SIZE]>>,
}

impl SparseBlockDevice {
    pub fn new(total_blocks: u64, max_resident_blocks: usize) -> Self {
        Self {
            total_blocks,
            max_resident_blocks,
            blocks: BTreeMap::new(),
        }
    }

    pub fn resident_blocks(&self) -> usize {
        self.blocks.len()
    }
}

impl BlockDevice for SparseBlockDevice {
    fn block_count(&self) -> u64 {
        self.total_blocks
    }

    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        if block >= self.total_blocks {
            return Err(BlockError::OutOfBounds);
        }
        if let Some(stored) = self.blocks.get(&block) {
            buffer.copy_from_slice(&stored[..]);
        } else {
            buffer.fill(0);
        }
        Ok(())
    }

    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        if block >= self.total_blocks {
            return Err(BlockError::OutOfBounds);
        }
        if buffer.iter().all(|&b| b == 0) {
            self.blocks.remove(&block);
            return Ok(());
        }
        if let Some(existing) = self.blocks.get_mut(&block) {
            existing.copy_from_slice(buffer);
            return Ok(());
        }
        if self.blocks.len() >= self.max_resident_blocks {
            return Err(BlockError::Io);
        }
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(BLOCK_SIZE)
            .map_err(|_| BlockError::Io)?;
        owned.extend_from_slice(buffer);
        let boxed: Box<[u8; BLOCK_SIZE]> = owned
            .into_boxed_slice()
            .try_into()
            .map_err(|_| BlockError::Io)?;
        self.blocks.insert(block, boxed);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}
