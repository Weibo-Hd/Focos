//! QEMU VirtIO-MMIO 块设备驱动（基于 `virtio-drivers`），实现 `BlockDevice`。

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::hint::spin_loop;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering, fence};

use virtio_drivers::device::blk::{BlkReq, BlkResp, VirtIOBlk};
use virtio_drivers::transport::mmio::{MmioTransport, VirtIOHeader};
use virtio_drivers::transport::{DeviceType, Transport};
use virtio_drivers::{BufferDirection, Hal, PhysAddr as VirtioPhysAddr};

use crate::block::{BLOCK_SIZE, BlockDevice, BlockError, ControllerStats};
use crate::hal;
use crate::mm::address::{KERNEL_MMIO_OFFSET, PAGE_SIZE, PhysAddr};
use crate::mm::frame::{alloc_raw_frames, dealloc_raw_frames};

/// 单次同步块读写轮询超时秒数（基于 `time` CSR，关中断时仍推进）。
const IO_TIMEOUT_SECS: u64 = 5;
/// 当 DTB 未提供有效基频时的默认超时 tick 数（按 10 MHz × 5s 估算）。
const FALLBACK_TIMEOUT_TICKS: u64 = 50_000_000;
/// VirtIO 块设备 `VIRTIO_BLK_F_FLUSH` 特性位（VirtIO 1.2 规范 5.2.3 节）。
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

/// 为 `virtio-drivers` 提供的 DMA 与 MMIO 适配层。
pub struct VirtIOHal;

static VIRTIO_DMA_PAGES: AtomicUsize = AtomicUsize::new(0);

unsafe impl Hal for VirtIOHal {
    fn dma_alloc(pages: usize, _direction: BufferDirection) -> (VirtioPhysAddr, NonNull<u8>) {
        let base_ppn = alloc_raw_frames(pages).expect("VirtIO DMA allocation failed");
        let pa = base_ppn.start_addr().0;
        // 恒等映射下物理地址即内核可读写虚拟地址。
        let vaddr = NonNull::new(pa as *mut u8).expect("VirtIO DMA address is null");
        VIRTIO_DMA_PAGES.fetch_add(pages, Ordering::Relaxed);
        (pa, vaddr)
    }

    unsafe fn dma_dealloc(paddr: VirtioPhysAddr, _vaddr: NonNull<u8>, pages: usize) -> i32 {
        dealloc_raw_frames(PhysAddr(paddr).floor(), pages);
        VIRTIO_DMA_PAGES.fetch_sub(pages, Ordering::Relaxed);
        0
    }

    unsafe fn mmio_phys_to_virt(paddr: VirtioPhysAddr, _size: usize) -> NonNull<u8> {
        let va = paddr
            .checked_add(KERNEL_MMIO_OFFSET)
            .expect("MMIO virtual address overflow");
        NonNull::new(va as *mut u8).expect("MMIO virtual address is null")
    }

    unsafe fn share(buffer: NonNull<[u8]>, _direction: BufferDirection) -> VirtioPhysAddr {
        fence(Ordering::SeqCst);
        buffer.as_ptr() as *mut u8 as usize
    }

    unsafe fn unshare(_paddr: VirtioPhysAddr, _buffer: NonNull<[u8]>, _direction: BufferDirection) {
        fence(Ordering::SeqCst);
    }
}

/// 独立堆分配的 DMA 中转缓冲区，确保轮询超时时不会引发栈帧或堆内存 UAF。
struct IoBuffers {
    req: Box<BlkReq>,
    resp: Box<BlkResp>,
    data: Box<[u8; BLOCK_SIZE]>,
}

/// 基于 VirtIO-MMIO 的同步块设备，实现统一 `BlockDevice` 接口与有界轮询超时。
pub struct VirtIOBlock {
    inner: VirtIOBlk<VirtIOHal, MmioTransport>,
    capacity: u64,
    supports_flush: bool,
    timeout_ticks: u64,
    buffers: Option<IoBuffers>,
    timed_out: bool,
    stats: ControllerStats,
}

impl VirtIOBlock {
    pub fn read_only(&self) -> bool {
        self.inner.readonly()
    }

    /// 扫描 DTB 提供的 `virtio,mmio` 物理基址列表，探测并初始化所有 VirtIO 块设备。
    ///
    /// `timebase_hz` 用于将轮询超时换算为 `time` CSR tick 数。
    ///
    /// # Safety
    /// 调用者须保证内核页表已激活（`KERNEL_MMIO_OFFSET` 映射有效），
    /// 且 `mmio_phys_addrs` 来自可信 DTB、不存在同一设备的重复驱动实例。
    pub unsafe fn probe_all(mmio_phys_addrs: &[usize], timebase_hz: u64) -> Vec<Self> {
        let timeout_ticks = if timebase_hz > 0 {
            timebase_hz.saturating_mul(IO_TIMEOUT_SECS)
        } else {
            FALLBACK_TIMEOUT_TICKS
        };

        let mut found = Vec::new();
        for &paddr in mmio_phys_addrs {
            let Some(vaddr) = paddr.checked_add(KERNEL_MMIO_OFFSET) else {
                continue;
            };
            let Some(header) = NonNull::new(vaddr as *mut VirtIOHeader) else {
                continue;
            };
            // SAFETY: 地址来自 DTB `virtio,mmio` 节点，已映射在 KERNEL_MMIO_OFFSET。
            let Ok(mut transport) = (unsafe { MmioTransport::new(header) }) else {
                continue;
            };
            if transport.device_type() != DeviceType::Block {
                continue;
            }
            let supports_flush = (transport.read_device_features() & VIRTIO_BLK_F_FLUSH) != 0;
            let dma_before = VIRTIO_DMA_PAGES.load(Ordering::Relaxed);
            let Ok(blk) = VirtIOBlk::<VirtIOHal, MmioTransport>::new(transport) else {
                continue;
            };
            let dma_pages = VIRTIO_DMA_PAGES
                .load(Ordering::Relaxed)
                .saturating_sub(dma_before);
            let driver_buffer_bytes = dma_pages * PAGE_SIZE
                + core::mem::size_of::<BlkReq>()
                + core::mem::size_of::<BlkResp>()
                + BLOCK_SIZE;
            let capacity = blk.capacity();
            let buffers = IoBuffers {
                req: Box::new(BlkReq::default()),
                resp: Box::new(BlkResp::default()),
                data: Box::new([0u8; BLOCK_SIZE]),
            };
            found.push(Self {
                inner: blk,
                capacity,
                supports_flush,
                timeout_ticks,
                buffers: Some(buffers),
                timed_out: false,
                stats: ControllerStats {
                    driver_buffer_bytes,
                    ..ControllerStats::default()
                },
            });
        }
        found
    }

    /// 扫描 DTB 提供的 `virtio,mmio` 物理基址列表，探测并初始化首个 VirtIO 块设备。
    ///
    /// `timebase_hz` 用于将轮询超时换算为 `time` CSR tick 数。
    ///
    /// # Safety
    /// 调用者须保证内核页表已激活（`KERNEL_MMIO_OFFSET` 映射有效），
    /// 且 `mmio_phys_addrs` 来自可信 DTB、不存在同一设备的重复驱动实例。
    pub unsafe fn probe(mmio_phys_addrs: &[usize], timebase_hz: u64) -> Option<Self> {
        // SAFETY: 调用方已满足与 `probe_all` 相同的 DTB 与 MMIO 映射前提。
        unsafe { Self::probe_all(mmio_phys_addrs, timebase_hz) }
            .into_iter()
            .next()
    }

    /// 以 `time` CSR 做有界等待，直到目标 `token` 出现在 used ring 或超时。
    fn wait_token(&mut self, token: u16) -> Result<(), BlockError> {
        let start = hal::read_time();
        loop {
            if self.inner.peek_used() == Some(token) {
                return Ok(());
            }
            if hal::read_time().wrapping_sub(start) >= self.timeout_ticks {
                return Err(BlockError::Io);
            }
            spin_loop();
        }
    }
}

impl BlockDevice for VirtIOBlock {
    fn block_count(&self) -> u64 {
        self.capacity
    }

    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        if block >= self.capacity {
            return Err(BlockError::OutOfBounds);
        }
        if self.timed_out {
            return Err(BlockError::Io);
        }

        let mut bufs = self.buffers.take().ok_or(BlockError::Io)?;
        self.stats.read_submissions += 1;
        // SAFETY: `bufs` 位于堆上且在本请求完成前不被释放或别名访问。
        let token = match unsafe {
            self.inner.read_blocks_nb(
                block as usize,
                &mut bufs.req,
                &mut bufs.data[..],
                &mut bufs.resp,
            )
        } {
            Ok(token) => token,
            Err(_) => {
                self.stats.failures += 1;
                self.buffers = Some(bufs);
                return Err(BlockError::Io);
            }
        };

        if self.wait_token(token).is_err() {
            // 请求仍在设备侧飞行：故意泄露堆中转缓冲区并标记设备失效，避免后续 DMA 写坏释放内存。
            self.stats.failures += 1;
            self.timed_out = true;
            core::mem::forget(bufs);
            return Err(BlockError::Io);
        }

        // SAFETY: 传入与 `read_blocks_nb` 相同的缓冲区与 token，且已确认出现在 used ring。
        let res = unsafe {
            self.inner
                .complete_read_blocks(token, &bufs.req, &mut bufs.data[..], &mut bufs.resp)
        };
        if res.is_ok() {
            buffer.copy_from_slice(&bufs.data[..]);
            self.stats.read_bytes += BLOCK_SIZE as u64;
        } else {
            self.stats.failures += 1;
        }
        self.buffers = Some(bufs);
        res.map_err(|_| BlockError::Io)
    }

    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        if block >= self.capacity {
            return Err(BlockError::OutOfBounds);
        }
        if self.timed_out {
            return Err(BlockError::Io);
        }

        let mut bufs = self.buffers.take().ok_or(BlockError::Io)?;
        bufs.data.copy_from_slice(buffer);
        self.stats.write_submissions += 1;
        // SAFETY: `bufs` 位于堆上且在本请求完成前不被释放或别名访问。
        let token = match unsafe {
            self.inner.write_blocks_nb(
                block as usize,
                &mut bufs.req,
                &bufs.data[..],
                &mut bufs.resp,
            )
        } {
            Ok(token) => token,
            Err(_) => {
                self.stats.failures += 1;
                self.buffers = Some(bufs);
                return Err(BlockError::Io);
            }
        };

        if self.wait_token(token).is_err() {
            // 请求仍在设备侧飞行：泄露中转缓冲区并标记设备失效，避免 UAF。
            self.stats.failures += 1;
            self.timed_out = true;
            core::mem::forget(bufs);
            return Err(BlockError::Io);
        }

        // SAFETY: 传入与 `write_blocks_nb` 相同的缓冲区与 token，且已确认出现在 used ring。
        let res = unsafe {
            self.inner
                .complete_write_blocks(token, &bufs.req, &bufs.data[..], &mut bufs.resp)
        };
        self.buffers = Some(bufs);
        if res.is_ok() {
            self.stats.write_bytes += BLOCK_SIZE as u64;
        } else {
            self.stats.failures += 1;
        }
        res.map_err(|_| BlockError::Io)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        if !self.supports_flush {
            return Err(BlockError::Unsupported);
        }
        if self.timed_out {
            return Err(BlockError::Io);
        }
        // 注：virtio-drivers 0.7.5 未暴露非阻塞 flush_nb，此处调用其同步 flush 接口。
        self.stats.flush_submissions += 1;
        match self.inner.flush() {
            Ok(()) => Ok(()),
            Err(virtio_drivers::Error::Unsupported) => {
                self.stats.flush_submissions -= 1;
                Err(BlockError::Unsupported)
            }
            Err(_) => {
                self.stats.failures += 1;
                Err(BlockError::Io)
            }
        }
    }

    fn controller_stats(&self) -> Option<ControllerStats> {
        Some(self.stats)
    }

    fn reset_controller_stats(&mut self) {
        self.stats = ControllerStats {
            driver_cache_bytes: self.stats.driver_cache_bytes,
            driver_readahead_bytes: self.stats.driver_readahead_bytes,
            driver_buffer_bytes: self.stats.driver_buffer_bytes,
            ..ControllerStats::default()
        };
    }
}
