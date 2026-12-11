//! 进程独占的数据页、按 ELF 段权限装载及 Linux 初始用户栈。
use super::abi::{
    MCL_CURRENT, MCL_FUTURE, MCL_ONFAULT, MLOCK_ONFAULT, RLIMIT_AS, RLIMIT_DATA, RLIMIT_MEMLOCK,
    RLIMIT_STACK,
};
use super::{
    elf::Headers,
    error::*,
    filemap::{FileMappings, FilePage},
    files::Executable,
};
use crate::fs::{FsError, NodeKind, OpenFileDescription, OpenFlags};
use crate::hal::UserContext;
use crate::mm::address::PhysPageNum;
use crate::mm::address::USER_END;
use crate::mm::{
    self, FrameTracker, PAGE_SIZE, PTEFlags as Flags, PageTable, VirtAddr, VirtPageNum,
};
use alloc::{collections::BTreeMap, rc::Rc, sync::Arc};
use alloc::{string::String, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};
use elf::abi;

pub(super) const SIGNAL_RETURN: usize = USER_END - PAGE_SIZE;
const STACK_TOP: usize = SIGNAL_RETURN;
const INITIAL_STACK: usize = 32 * 1024;
pub(super) const STACK_CAPACITY: usize = 8 * 1024 * 1024;
const STACK_LIMIT_BASE: usize = STACK_TOP - STACK_CAPACITY;
const MMAP_END: usize = STACK_LIMIT_BASE - PAGE_SIZE;
const ARG_MAX: usize = 128 * 1024;
const USER_MIN: usize = 64 * 1024;
const PIE_BASE: usize = 0x40_0000;

/// 旧版 basic 把代码和数据放进同一 PT_LOAD。用已分配的 ELF 节缩小页权限；
/// 没有节表时保留段的权限需求。混合页在装载时可写，第一次取指时单页切换为 RX。
fn elf_page_flags(elf: &Headers, page: u64, flags: Flags) -> Result<Flags> {
    if !flags.contains(Flags::W | Flags::X) {
        return Ok(flags);
    }
    let Some(sections) = elf.section_headers() else {
        return Ok(flags);
    };
    let mut page_flags = Flags::R;
    for s in sections.iter() {
        if s.sh_size == 0 || s.sh_flags & u64::from(abi::SHF_ALLOC) == 0 {
            continue;
        }
        let end = s.sh_addr.checked_add(s.sh_size).ok_or(ENOEXEC)?;
        if s.sh_addr < page + PAGE_SIZE as u64 && end > page {
            if s.sh_flags & u64::from(abi::SHF_WRITE) != 0 {
                page_flags |= Flags::W;
            }
            if s.sh_flags & u64::from(abi::SHF_EXECINSTR) != 0 {
                page_flags |= Flags::X;
            }
        }
    }
    Ok(page_flags)
}

static NEXT_SHARED_ANON_ID: AtomicU64 = AtomicU64::new(1);

fn next_shared_anon_id() -> u64 {
    NEXT_SHARED_ANON_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
enum PageFrame {
    Private(RefCell<Rc<FrameTracker>>),
    SharedAnon(Rc<FrameTracker>, u64),
    Shared {
        page: Rc<FilePage>,
        may_write: bool,
    },
    FilePrivate {
        page: Rc<FilePage>,
        copy: RefCell<Option<Rc<FrameTracker>>>,
    },
}
impl PageFrame {
    fn zeroed() -> Result<Self> {
        Ok(Self::Private(RefCell::new(Rc::new(
            mm::alloc_frame().ok_or(ENOMEM)?,
        ))))
    }
    fn ppn(&self) -> PhysPageNum {
        match self {
            Self::Private(f) => f.borrow().ppn,
            Self::SharedAnon(f, _) => f.ppn,
            Self::Shared { page, .. } => page.frame.ppn,
            Self::FilePrivate { page, copy } => {
                copy.borrow().as_ref().map_or(page.frame.ppn, |f| f.ppn)
            }
        }
    }
    fn present(&self) -> bool {
        match self {
            Self::Private(_) | Self::SharedAnon(_, _) => true,
            Self::Shared { page, .. } | Self::FilePrivate { page, .. } => page.present(),
        }
    }
    fn needs_copy(&self) -> bool {
        match self {
            Self::Private(f) => Rc::strong_count(&f.borrow()) > 1,
            Self::Shared { .. } | Self::SharedAnon(_, _) => false,
            Self::FilePrivate { copy, .. } => copy
                .borrow()
                .as_ref()
                .is_none_or(|f| Rc::strong_count(f) > 1),
        }
    }
    fn pte_flags(&self, flags: Flags) -> Flags {
        if flags.contains(Flags::W) && self.needs_copy() {
            flags - Flags::W
        } else {
            flags
        }
    }
    fn make_private(&self) -> Result<()> {
        if !self.needs_copy() {
            return Ok(());
        }
        let dst = Rc::new(mm::alloc_frame().ok_or(ENOMEM)?);
        // SAFETY: 单 hart 已退出用户态。新帧尚未发布，与源帧互不重叠。
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.ppn().start_addr().0 as *const u8,
                dst.ppn.start_addr().0 as *mut u8,
                PAGE_SIZE,
            );
        }
        match self {
            Self::Private(f) => {
                f.replace(dst);
            }
            Self::FilePrivate { copy, .. } => {
                copy.replace(Some(dst));
            }
            Self::Shared { .. } | Self::SharedAnon(_, _) => unreachable!(),
        }
        Ok(())
    }
}
struct Page {
    frame: PageFrame,
    flags: Flags,
    text_reloc: bool,
    relocation_pending: bool,
    locked: bool,
    is_stack: bool,
}

enum TailKind {
    Private {
        lazy_locked: bool,
    },
    SharedAnon(u64),
    SharedFile {
        file: Arc<OpenFileDescription>,
        last_offset: u64,
        may_write: bool,
    },
}

struct LoadedElf {
    entry: usize,
    base: usize,
    end: usize,
    phdr: usize,
    phent: usize,
    phnum: usize,
    interpreter: Option<String>,
}

#[derive(Clone)]
struct ShmAttachment {
    base: usize,
    ranges: Vec<Range<usize>>,
    shmid: i32,
}

#[derive(Clone)]
struct AnonArea {
    range: Range<usize>,
    flags: Flags,
    locked: bool,
    is_stack: bool,
}

pub struct Memory {
    table: RefCell<PageTable>,
    pages: RefCell<BTreeMap<VirtPageNum, Page>>,
    /// 尚未分配物理页帧的私有匿名映射区间（与 `pages` 严格互斥，按 `range.start` 升序无重叠）。
    lazy_anon: RefCell<Vec<AnonArea>>,
    file_revision: u64,
    heap_base: usize,
    brk: usize,
    stack_limit: Rc<Cell<[usize; 2]>>,
    rlimits: Rc<RefCell<[[usize; 2]; 16]>>,
    privileged: Cell<bool>,
    virtual_bytes: Cell<usize>,
    data_bytes: Cell<usize>,
    locked_bytes: Arc<AtomicU64>,
    def_locked: bool,
    def_lock_onfault: bool,
    shm_attachments: Vec<ShmAttachment>,
    detached_shm: Vec<i32>,
}

impl Memory {
    fn empty() -> Result<Self> {
        let mut rlimits = [[usize::MAX; 2]; 16];
        rlimits[RLIMIT_STACK] = [STACK_CAPACITY; 2];
        Ok(Self {
            rlimits: Rc::new(RefCell::new(rlimits)),
            privileged: Cell::new(false),
            virtual_bytes: Cell::new(0),
            data_bytes: Cell::new(0),
            locked_bytes: Arc::new(AtomicU64::new(0)),
            def_locked: false,
            def_lock_onfault: false,
            table: RefCell::new(PageTable::new_user(mm::kernel_root_ppn()).ok_or(ENOMEM)?),
            pages: RefCell::new(BTreeMap::new()),
            lazy_anon: RefCell::new(Vec::new()),
            file_revision: 0,
            heap_base: 0,
            brk: 0,
            stack_limit: Rc::new(Cell::new([STACK_CAPACITY; 2])),
            shm_attachments: Vec::new(),
            detached_shm: Vec::new(),
        })
    }

    pub fn set_stack_limit(&mut self, limit: Rc<Cell<[usize; 2]>>) {
        self.stack_limit = limit;
    }

    pub fn set_rlimits(&mut self, rlimits: Rc<RefCell<[[usize; 2]; 16]>>) {
        self.rlimits = rlimits;
    }

    pub fn set_privileged(&self, privileged: bool) {
        self.privileged.set(privileged);
    }

    fn rlimit_cur(&self, res: usize) -> usize {
        self.rlimits.borrow()[res][0]
    }

    pub fn locked_bytes_counter(&self) -> Arc<AtomicU64> {
        self.locked_bytes.clone()
    }

    /// 按 Linux `/proc/<pid>/maps` 格式导出当前地址空间的已映射与懒分配匿名区间。
    pub fn format_maps(&self) -> alloc::string::String {
        use core::fmt::Write;
        let heap_start = self
            .heap_base
            .checked_next_multiple_of(PAGE_SIZE)
            .unwrap_or(usize::MAX);
        let heap_end = self
            .brk
            .checked_next_multiple_of(PAGE_SIZE)
            .unwrap_or(usize::MAX);
        let has_heap = self.heap_base != 0 && self.brk > self.heap_base && heap_start < heap_end;
        let classify_private_anon =
            |start: usize, end: usize, is_stack: bool| -> alloc::string::String {
                if is_stack {
                    alloc::string::String::from(" [stack]")
                } else if has_heap && start >= heap_start && end <= heap_end {
                    alloc::string::String::from(" [heap]")
                } else {
                    alloc::string::String::new()
                }
            };
        struct Seg {
            start: usize,
            end: usize,
            flags: Flags,
            shared: bool,
            shared_anon_id: u64,
            file_offset: u64,
            dev: u64,
            ino: u64,
            label: alloc::string::String,
        }
        let mut segs: Vec<Seg> = Vec::new();
        let mut file_meta_cache: BTreeMap<usize, (u64, u64, bool)> = BTreeMap::new();
        for (&vpn, page) in self.pages.borrow().range(..VirtAddr(SIGNAL_RETURN).floor()) {
            let start = vpn.start_addr().0;
            let end = start + PAGE_SIZE;
            let shared = matches!(
                page.frame,
                PageFrame::SharedAnon(_, _) | PageFrame::Shared { .. }
            );
            let (shared_anon_id, file_offset, dev, ino, label) = match &page.frame {
                PageFrame::Shared { page: fp, .. } | PageFrame::FilePrivate { page: fp, .. } => {
                    let file = fp.file();
                    let file_key = alloc::sync::Arc::as_ptr(&file) as usize;
                    let (dev, ino, deleted) =
                        *file_meta_cache.entry(file_key).or_insert_with(|| {
                            file.stat()
                                .map_or((0, file.ino(), false), |m| (m.dev, m.ino, m.nlink == 0))
                        });
                    let path = file.path_hint();
                    let label = if path.is_empty() {
                        alloc::string::String::new()
                    } else if deleted {
                        alloc::format!(" {path} (deleted)")
                    } else {
                        alloc::format!(" {path}")
                    };
                    (0, fp.offset(), dev, ino, label)
                }
                PageFrame::Private(_) => {
                    (0, 0, 0, 0, classify_private_anon(start, end, page.is_stack))
                }
                PageFrame::SharedAnon(_, rid) => (*rid, 0, 0, 0, alloc::string::String::new()),
            };
            segs.push(Seg {
                start,
                end,
                flags: page.flags,
                shared,
                shared_anon_id,
                file_offset,
                dev,
                ino,
                label,
            });
        }
        for area in self.lazy_anon.borrow().iter() {
            if area.is_stack || !has_heap {
                segs.push(Seg {
                    start: area.range.start,
                    end: area.range.end,
                    flags: area.flags,
                    shared: false,
                    shared_anon_id: 0,
                    file_offset: 0,
                    dev: 0,
                    ino: 0,
                    label: classify_private_anon(area.range.start, area.range.end, area.is_stack),
                });
                continue;
            }
            let mut cuts = [area.range.start, area.range.end, heap_start, heap_end];
            cuts.sort_unstable();
            for pair in cuts.windows(2) {
                let s = pair[0].max(area.range.start);
                let e = pair[1].min(area.range.end);
                if s >= e {
                    continue;
                }
                segs.push(Seg {
                    start: s,
                    end: e,
                    flags: area.flags,
                    shared: false,
                    shared_anon_id: 0,
                    file_offset: 0,
                    dev: 0,
                    ino: 0,
                    label: classify_private_anon(s, e, false),
                });
            }
        }
        segs.sort_unstable_by_key(|s| s.start);
        let mut merged: Vec<Seg> = Vec::new();
        for seg in segs {
            let can_merge = if let Some(last) = merged.last() {
                last.end == seg.start
                    && last.flags == seg.flags
                    && last.shared == seg.shared
                    && last.shared_anon_id == seg.shared_anon_id
                    && last.dev == seg.dev
                    && last.ino == seg.ino
                    && last.label == seg.label
                    && (last.ino == 0
                        || last
                            .file_offset
                            .saturating_add((last.end - last.start) as u64)
                            == seg.file_offset)
            } else {
                false
            };
            if can_merge {
                merged.last_mut().unwrap().end = seg.end;
            } else {
                merged.push(seg);
            }
        }
        let mut out = alloc::string::String::new();
        for seg in merged {
            let r = if seg.flags.contains(Flags::R) {
                'r'
            } else {
                '-'
            };
            let w = if seg.flags.contains(Flags::W) {
                'w'
            } else {
                '-'
            };
            let x = if seg.flags.contains(Flags::X) {
                'x'
            } else {
                '-'
            };
            let s = if seg.shared { 's' } else { 'p' };
            let major = ((seg.dev >> 8) & 0xfff) | ((seg.dev >> 32) & 0xffff_f000);
            let minor = (seg.dev & 0xff) | ((seg.dev >> 12) & 0xffff_ff00);
            let _ = writeln!(
                out,
                "{:012x}-{:012x} {r}{w}{x}{s} {:08x} {major:02x}:{minor:02x} {}{}",
                seg.start, seg.end, seg.file_offset, seg.ino, seg.label
            );
        }
        out
    }

    fn locked_bytes_usize(&self) -> usize {
        self.locked_bytes.load(Ordering::Relaxed) as usize
    }

    fn range_accounting(&self, range: Range<usize>) -> (usize, usize, usize) {
        let end = range.end.min(SIGNAL_RETURN);
        if range.start >= end {
            return (0, 0, 0);
        }
        let first = VirtAddr(range.start).floor();
        let last = VirtPageNum(end.div_ceil(PAGE_SIZE));
        let mut bytes = (0, 0, 0);
        for (&vpn, page) in self.pages.borrow().range(first..last) {
            let start = vpn.start_addr().0;
            let len = (start + PAGE_SIZE).min(end) - start.max(range.start);
            bytes.0 += len;
            bytes.1 += len * usize::from(Self::is_page_data(page));
            bytes.2 += len * usize::from(page.locked);
        }
        let areas = self.lazy_anon.borrow();
        let i = areas.partition_point(|area| area.range.end <= range.start);
        for area in areas[i..].iter().take_while(|area| area.range.start < end) {
            let len = area.range.end.min(end) - area.range.start.max(range.start);
            bytes.0 += len;
            bytes.1 += len * usize::from(!area.is_stack && Self::is_anon_data(area.flags));
            bytes.2 += len * usize::from(area.locked);
        }
        bytes
    }

    fn apply_accounting_delta(&self, before: (usize, usize, usize), after: (usize, usize, usize)) {
        self.virtual_bytes
            .set(self.virtual_bytes.get() - before.0 + after.0);
        self.data_bytes
            .set(self.data_bytes.get() - before.1 + after.1);
        self.locked_bytes.store(
            (self.locked_bytes_usize() - before.2 + after.2) as u64,
            Ordering::Relaxed,
        );
    }

    fn recompute_all_accounting(&self) {
        let before = (
            self.user_virtual_bytes(),
            self.user_data_bytes(),
            self.locked_bytes_usize(),
        );
        self.apply_accounting_delta(before, self.range_accounting(0..SIGNAL_RETURN));
    }

    fn user_virtual_bytes(&self) -> usize {
        self.virtual_bytes.get()
    }

    fn is_private_data_page(page: &Page) -> bool {
        !page.is_stack
            && matches!(
                page.frame,
                PageFrame::Private(_) | PageFrame::FilePrivate { .. }
            )
    }

    fn is_page_data(page: &Page) -> bool {
        Self::is_private_data_page(page)
            && page.flags.contains(Flags::W)
            && !page.relocation_pending
    }

    fn is_anon_data(flags: Flags) -> bool {
        flags.contains(Flags::W)
    }

    fn user_data_bytes(&self) -> usize {
        self.data_bytes.get()
    }

    fn range_locked_bytes(&self, range: Range<usize>) -> usize {
        self.range_accounting(range).2
    }

    pub fn token(&self) -> usize {
        self.table.borrow().token()
    }

    pub fn resident_kib(&self) -> u64 {
        (self.pages.borrow().len() * (PAGE_SIZE / 1024)) as u64
    }

    fn has_page(&self, vpn: VirtPageNum) -> bool {
        self.pages.borrow().contains_key(&vpn)
    }

    fn anon_flags(&self, vpn: VirtPageNum) -> Option<Flags> {
        self.anon_properties(vpn).map(|(flags, _, _)| flags)
    }

    fn anon_properties(&self, vpn: VirtPageNum) -> Option<(Flags, bool, bool)> {
        let addr = vpn.start_addr().0;
        let areas = self.lazy_anon.borrow();
        let i = areas.partition_point(|a| a.range.end <= addr);
        areas
            .get(i)
            .filter(|a| a.range.start <= addr)
            .map(|a| (a.flags, a.locked, a.is_stack))
    }

    fn range_overlaps_anon(&self, lo: usize, hi: usize) -> bool {
        if lo >= hi {
            return false;
        }
        let areas = self.lazy_anon.borrow();
        let i = areas.partition_point(|a| a.range.end <= lo);
        areas.get(i).is_some_and(|a| a.range.start < hi)
    }

    fn is_range_covered(&self, start: usize, end: usize) -> bool {
        let mut cur = start;
        let pages = self.pages.borrow();
        let areas = self.lazy_anon.borrow();
        let mut piter = pages
            .range(VirtPageNum(start / PAGE_SIZE)..VirtPageNum(end / PAGE_SIZE))
            .peekable();
        let mut ai = areas.partition_point(|a| a.range.end <= cur);
        while cur < end {
            if let Some(a) = areas.get(ai)
                && a.range.start <= cur
            {
                cur = a.range.end.min(end);
                ai += 1;
                continue;
            }
            if piter
                .peek()
                .is_some_and(|(vpn, _)| vpn.start_addr().0 == cur)
            {
                piter.next();
                cur += PAGE_SIZE;
                continue;
            }
            return false;
        }
        true
    }

    /// 从 `lazy_anon` 中移除 `[range.start, range.end)`；若将某区间一分为二，调用方须预先 `try_reserve(1)`。
    fn remove_anon_range_reserved(&self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let mut areas = self.lazy_anon.borrow_mut();
        let mut i = areas.partition_point(|a| a.range.end <= range.start);
        while i < areas.len() && areas[i].range.start < range.end {
            let a = areas[i].clone();
            if range.start <= a.range.start && range.end >= a.range.end {
                areas.remove(i);
            } else if range.start <= a.range.start {
                areas[i].range.start = range.end;
                i += 1;
            } else if range.end >= a.range.end {
                areas[i].range.end = range.start;
                i += 1;
            } else {
                areas[i].range.end = range.start;
                areas.insert(
                    i + 1,
                    AnonArea {
                        range: range.end..a.range.end,
                        flags: a.flags,
                        locked: a.locked,
                        is_stack: a.is_stack,
                    },
                );
                break;
            }
        }
    }

    /// 插入与现有 `lazy_anon` 不重叠的区间，并合并相邻同权限区间；调用方须预先 `try_reserve(1)`。
    fn insert_anon_area_reserved(&self, area: AnonArea) {
        let AnonArea {
            ref range,
            flags,
            locked,
            is_stack,
        } = area;
        if range.is_empty() {
            return;
        }
        let mut areas = self.lazy_anon.borrow_mut();
        let i = areas.partition_point(|a| a.range.start < range.start);
        let merge_prev = i > 0
            && areas[i - 1].range.end == range.start
            && areas[i - 1].flags == flags
            && areas[i - 1].locked == locked
            && areas[i - 1].is_stack == is_stack;
        let merge_next = i < areas.len()
            && areas[i].range.start == range.end
            && areas[i].flags == flags
            && areas[i].locked == locked
            && areas[i].is_stack == is_stack;
        match (merge_prev, merge_next) {
            (true, true) => {
                let end = areas[i].range.end;
                areas[i - 1].range.end = end;
                areas.remove(i);
            }
            (true, false) => areas[i - 1].range.end = range.end,
            (false, true) => areas[i].range.start = range.start,
            (false, false) => areas.insert(i, area),
        }
    }

    /// 更新 `lazy_anon` 中与 `range` 重叠子区间的权限，并合并相邻同权限区间；调用方须预先 `try_reserve(2)`。
    fn update_anon_range_reserved(
        &self,
        range: Range<usize>,
        flags: Option<Flags>,
        locked: Option<bool>,
    ) {
        if range.is_empty() {
            return;
        }
        let mut areas = self.lazy_anon.borrow_mut();
        let mut i = areas.partition_point(|a| a.range.end <= range.start);
        let first = i.saturating_sub(1);
        while i < areas.len() && areas[i].range.start < range.end {
            let a = areas[i].clone();
            let flags = flags.unwrap_or(a.flags);
            let locked = locked.unwrap_or(a.locked);
            if a.flags == flags && a.locked == locked {
                i += 1;
                continue;
            }
            let lo = a.range.start.max(range.start);
            let hi = a.range.end.min(range.end);
            areas.remove(i);
            if a.range.start < lo {
                areas.insert(
                    i,
                    AnonArea {
                        range: a.range.start..lo,
                        flags: a.flags,
                        locked: a.locked,
                        is_stack: a.is_stack,
                    },
                );
                i += 1;
            }
            areas.insert(
                i,
                AnonArea {
                    range: lo..hi,
                    flags,
                    locked,
                    is_stack: a.is_stack,
                },
            );
            i += 1;
            if hi < a.range.end {
                areas.insert(
                    i,
                    AnonArea {
                        range: hi..a.range.end,
                        flags: a.flags,
                        locked: a.locked,
                        is_stack: a.is_stack,
                    },
                );
                i += 1;
            }
        }
        let end = (i + 1).min(areas.len());
        if first < end {
            let mut write = first;
            for read in first + 1..end {
                if Self::can_merge_anon(&areas[write], &areas[read]) {
                    areas[write].range.end = areas[read].range.end;
                } else {
                    write += 1;
                    areas.swap(write, read);
                }
            }
            areas.drain(write + 1..end);
        }
    }

    fn can_merge_anon(prev: &AnonArea, next: &AnonArea) -> bool {
        prev.range.end == next.range.start
            && prev.flags == next.flags
            && prev.locked == next.locked
            && prev.is_stack == next.is_stack
    }

    fn coalesce_anon_areas(areas: &mut Vec<AnonArea>) {
        areas.dedup_by(|next, prev| {
            if Self::can_merge_anon(prev, next) {
                prev.range.end = next.range.end;
                true
            } else {
                false
            }
        });
    }

    fn materialize_anon_page(&self, vpn: VirtPageNum, required: Flags) -> Result<bool> {
        let Some((flags, locked, is_stack)) = self.anon_properties(vpn) else {
            return Ok(false);
        };
        if flags.is_empty() || (!required.is_empty() && !flags.contains(required)) {
            return Ok(false);
        }
        self.lazy_anon
            .borrow_mut()
            .try_reserve(1)
            .map_err(|_| ENOMEM)?;
        let frame = PageFrame::zeroed()?;
        if !self
            .table
            .borrow_mut()
            .map(vpn, frame.ppn(), frame.pte_flags(flags) | Flags::U)
        {
            self.table.borrow_mut().prune_user_path(vpn);
            return Err(ENOMEM);
        }
        let va = vpn.start_addr().0;
        self.remove_anon_range_reserved(va..va + PAGE_SIZE);
        let prev = self.pages.borrow_mut().insert(
            vpn,
            Page {
                frame,
                flags,
                text_reloc: false,
                relocation_pending: false,
                locked,
                is_stack,
            },
        );
        // 实体页沿用原匿名页的锁状态，锁页字节数不变。
        assert!(prev.is_none(), "lazy anon overlaps materialized page");
        if flags.contains(Flags::X) {
            crate::hal::sync_instruction_cache();
        }
        Ok(true)
    }

    fn insert(&mut self, vpn: VirtPageNum, flags: Flags) -> Result<()> {
        if !(USER_MIN..USER_END).contains(&vpn.start_addr().0) {
            return Err(EINVAL);
        }
        let frame = PageFrame::zeroed()?;
        self.insert_frame(vpn, flags, frame)
    }

    fn insert_frame(&mut self, vpn: VirtPageNum, flags: Flags, frame: PageFrame) -> Result<()> {
        let address = vpn.start_addr().0;
        if !(USER_MIN..USER_END).contains(&address)
            || self.anon_flags(vpn).is_some()
            || self.has_page(vpn)
        {
            return Err(EINVAL);
        }
        let pte_flags = if flags.is_empty() { Flags::R } else { flags };
        if !self
            .table
            .get_mut()
            .map(vpn, frame.ppn(), frame.pte_flags(pte_flags) | Flags::U)
        {
            return Err(ENOMEM);
        }
        if flags.is_empty() || !frame.present() {
            assert!(self.table.get_mut().unmap(vpn));
        }
        self.pages.get_mut().insert(
            vpn,
            Page {
                frame,
                flags,
                text_reloc: false,
                relocation_pending: false,
                locked: false,
                is_stack: false,
            },
        );
        let added = self.range_accounting(address..address + PAGE_SIZE);
        self.apply_accounting_delta((0, 0, 0), added);
        Ok(())
    }

    pub fn fork(&self) -> Result<Self> {
        let mut new = Self::empty()?;
        new.heap_base = self.heap_base;
        new.brk = self.brk;
        new.stack_limit = Rc::new(Cell::new(self.stack_limit.get()));
        new.shm_attachments = self.shm_attachments.clone();
        let anon = self.lazy_anon.borrow();
        new.lazy_anon
            .get_mut()
            .try_reserve_exact(anon.len())
            .map_err(|_| ENOMEM)?;
        new.lazy_anon
            .get_mut()
            .extend(anon.iter().cloned().map(|mut area| {
                area.locked = false;
                area
            }));
        Self::coalesce_anon_areas(new.lazy_anon.get_mut());
        drop(anon);
        let pages = self.pages.borrow();
        new.file_revision = self.file_revision;
        for (&vpn, p) in pages.iter() {
            new.insert_frame(vpn, p.flags, p.frame.clone())?;
            let child_page = new.pages.get_mut().get_mut(&vpn).expect("just inserted");
            child_page.text_reloc = p.text_reloc;
            child_page.relocation_pending = p.relocation_pending;
            child_page.is_stack = p.is_stack;
            if p.flags.contains(Flags::W) && p.frame.present() && p.frame.needs_copy() {
                assert!(self.table.borrow_mut().map(
                    vpn,
                    p.frame.ppn(),
                    p.frame.pte_flags(p.flags) | Flags::U
                ));
            }
        }
        new.virtual_bytes.set(self.user_virtual_bytes());
        new.data_bytes.set(self.user_data_bytes());
        Ok(new)
    }

    /// 从用户栈保护页向下选 ET_DYN 解释器的空闲区间，保持每个 PT_LOAD 的对齐。
    fn interpreter_bias(&self, elf: &Headers) -> Result<usize> {
        let mut low = usize::MAX;
        let mut high = 0;
        let mut align = PAGE_SIZE;
        for h in elf
            .segments()
            .iter()
            .filter(|h| h.p_type == abi::PT_LOAD && h.p_memsz != 0)
        {
            if h.p_align > 1 && !h.p_align.is_power_of_two() {
                return Err(ENOEXEC);
            }
            align = align.max(h.p_align as usize);
            low = low.min(h.p_vaddr as usize & !(PAGE_SIZE - 1));
            high = high.max(
                h.p_vaddr
                    .checked_add(h.p_memsz)
                    .and_then(|v| v.checked_next_multiple_of(PAGE_SIZE as u64))
                    .ok_or(ENOEXEC)? as usize,
            );
        }
        if high == 0 {
            return Err(ENOEXEC);
        }
        let bias = |ceiling: usize| {
            ceiling
                .checked_sub(high)
                .map(|b| b & !(align - 1))
                .ok_or(ENOEXEC)
        };
        let mut base = bias(MMAP_END)?;
        for (&vpn, _) in self.pages.borrow().iter().rev() {
            let at = vpn.start_addr().0;
            if at + PAGE_SIZE <= base + low {
                break;
            }
            if at < base + high {
                base = bias(at)?;
            }
        }
        if base + low < USER_MIN {
            return Err(ENOEXEC);
        }
        Ok(base)
    }

    fn map_elf(&mut self, file: &Executable, interpreter_image: bool) -> Result<LoadedElf> {
        let elf = Headers::read(file)?;
        let base: usize = match elf.ehdr.e_type {
            abi::ET_EXEC => 0,
            abi::ET_DYN if interpreter_image => self.interpreter_bias(&elf)?,
            abi::ET_DYN => PIE_BASE,
            _ => return Err(ENOEXEC),
        };
        let entry = base.checked_add(elf.ehdr.e_entry as usize).ok_or(ENOEXEC)?;
        let text_relocations = elf.text_relocations(file)?;
        let headers = elf.segments();
        let space = self;
        let mut image_end = 0;
        let mut interpreter = None;
        // 同一 ELF 的段可以共享一页，解释器不能覆盖主程序已发布的页。
        let occupied: Vec<_> = space.pages.borrow().keys().copied().collect();
        let mut phdr = 0;
        let mut has_entry = false;
        for segment in headers.iter() {
            if segment.p_type == abi::PT_INTERP {
                if segment.p_filesz == 0 || segment.p_filesz > 4096 {
                    return Err(ENOEXEC);
                }
                let data = file.read_bytes(segment.p_offset, segment.p_filesz as usize)?;
                let path = core::ffi::CStr::from_bytes_with_nul(&data)
                    .map_err(|_| ENOEXEC)?
                    .to_str()
                    .map_err(|_| ENOEXEC)?;
                if !path.starts_with('/') || interpreter.replace(String::from(path)).is_some() {
                    return Err(ENOEXEC);
                }
                continue;
            }
            if segment.p_type != abi::PT_LOAD {
                continue;
            }
            if segment.p_filesz > segment.p_memsz {
                return Err(ENOEXEC);
            }
            if segment.p_memsz == 0 {
                continue;
            }
            let begin = base.checked_add(segment.p_vaddr as usize).ok_or(ENOEXEC)?;
            let end = begin.checked_add(segment.p_memsz as usize).ok_or(ENOEXEC)?;
            if begin < USER_MIN
                || end > MMAP_END
                || (segment.p_align > 1
                    && (!segment.p_align.is_power_of_two()
                        || segment.p_vaddr % segment.p_align != segment.p_offset % segment.p_align))
            {
                return Err(ENOEXEC);
            }
            let mut flags = Flags::empty();
            if segment.p_flags & abi::PF_R != 0 {
                flags |= Flags::R;
            }
            if segment.p_flags & abi::PF_W != 0 {
                flags |= Flags::R | Flags::W;
            }
            if segment.p_flags & abi::PF_X != 0 {
                flags |= Flags::X;
            }
            if flags.is_empty() {
                return Err(ENOEXEC);
            }
            let file_size = usize::try_from(segment.p_filesz).map_err(|_| ENOEXEC)?;
            file.check_range(segment.p_offset, file_size)?;
            has_entry |= (begin..end).contains(&entry) && flags.contains(Flags::X);
            let file_end = segment
                .p_offset
                .checked_add(segment.p_filesz)
                .ok_or(ENOEXEC)?;
            let ph_end = elf
                .ehdr
                .e_phoff
                .checked_add(u64::from(elf.ehdr.e_phentsize) * headers.len() as u64)
                .ok_or(ENOEXEC)?;
            if elf.ehdr.e_phoff >= segment.p_offset && ph_end <= file_end {
                phdr = begin + (elf.ehdr.e_phoff - segment.p_offset) as usize;
            }
            for n in begin / PAGE_SIZE..end.div_ceil(PAGE_SIZE) {
                let vpn = VirtPageNum(n);
                if occupied.binary_search(&vpn).is_ok() {
                    return Err(ENOEXEC);
                }
                let mut flags = elf_page_flags(&elf, (n * PAGE_SIZE - base) as u64, flags)?;
                if let Some(p) = space.pages.get_mut().get(&vpn) {
                    flags |= p.flags;
                }
                let staged = space
                    .pages
                    .get_mut()
                    .get(&vpn)
                    .is_some_and(|p| p.relocation_pending)
                    || flags.contains(Flags::W | Flags::X);
                if staged {
                    flags = Flags::R | Flags::W;
                }
                if let Some(p) = space.pages.get_mut().get_mut(&vpn) {
                    p.flags = flags;
                    if !space
                        .table
                        .get_mut()
                        .map(vpn, p.frame.ppn(), p.flags | Flags::U)
                    {
                        return Err(ENOEXEC);
                    }
                } else {
                    space.insert(vpn, flags)?;
                }
                let page = space.pages.get_mut().get_mut(&vpn).ok_or(ENOEXEC)?;
                page.relocation_pending = staged;
                page.text_reloc |= text_relocations && segment.p_flags & abi::PF_X != 0;
                let addr = n * PAGE_SIZE;
                let lo = begin.max(addr);
                let hi = end.min(addr + PAGE_SIZE);
                let data_end = (begin + file_size).clamp(lo, hi);
                // SAFETY: 当前正在构造未发布的独占页，填充文件数据及段尾 BSS。
                let dest = unsafe { page.frame.ppn().as_bytes_mut() };
                if lo < data_end {
                    file.read_exact_at(
                        segment.p_offset + (lo - begin) as u64,
                        &mut dest[lo - addr..data_end - addr],
                    )?;
                }
                dest[data_end - addr..hi - addr].fill(0);
            }
            image_end = image_end.max(end.next_multiple_of(PAGE_SIZE));
        }
        let entry_vpn = VirtAddr(entry).floor();
        if !has_entry
            || !space
                .pages
                .borrow()
                .get(&entry_vpn)
                .is_some_and(|p| p.flags.contains(Flags::X) || p.relocation_pending)
        {
            return Err(ENOEXEC);
        }
        Ok(LoadedElf {
            entry,
            base,
            end: image_end,
            phdr,
            phent: elf.ehdr.e_phentsize as usize,
            phnum: headers.len(),
            interpreter,
        })
    }

    pub fn load(
        fs: &super::BootVolume,
        name: &str,
        file: &Executable,
        argv: &[Vec<u8>],
        env: &[Vec<u8>],
        stack_limit: usize,
        (caller_creds, exec_creds): (&super::Creds, &super::Creds),
    ) -> Result<(Self, UserContext)> {
        if stack_limit == 0 || stack_limit > STACK_CAPACITY {
            return Err(E2BIG);
        }
        let max_stack = stack_limit.min(STACK_CAPACITY).next_multiple_of(PAGE_SIZE);
        let strings_bytes = 16usize
            .checked_add(name.len() + 1)
            .and_then(|n| {
                argv.iter()
                    .chain(env.iter())
                    .try_fold(n, |acc, s| acc.checked_add(s.len() + 1))
            })
            .ok_or(E2BIG)?;
        let words_count = 1usize
            .checked_add(argv.len())
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_add(env.len()))
            .and_then(|n| n.checked_add(1 + 32))
            .ok_or(E2BIG)?;
        let required = strings_bytes
            .checked_add(words_count.checked_mul(8).ok_or(E2BIG)?)
            .and_then(|n| n.checked_add(32))
            .and_then(|n| n.checked_next_multiple_of(PAGE_SIZE))
            .ok_or(E2BIG)?;
        if required > max_stack {
            return Err(E2BIG);
        }
        let init_stack = required.max(INITIAL_STACK).min(max_stack);
        let stack_base = STACK_TOP - init_stack;
        let mut space = Self::empty()?;
        let image = space.map_elf(file, false)?;
        space.heap_base = image.end;
        space.brk = image.end;
        let (entry, loader_base) = if let Some(path) = image.interpreter {
            let loader = fs.executable_at(crate::fs::PathBase::Root, &path, caller_creds)?;
            let ld = space.map_elf(&loader, true)?;
            if ld.interpreter.is_some() {
                return Err(ENOEXEC);
            }
            (ld.entry, ld.base)
        } else {
            (image.entry, 0)
        };
        let trampoline = VirtAddr(SIGNAL_RETURN).floor();
        space.insert(trampoline, Flags::R | Flags::X)?;
        let code = crate::hal::SIGNAL_RETURN_CODE.map(u32::to_le_bytes);
        // SAFETY: 装载阶段的私有页，尚未进入用户态。
        unsafe {
            space.pages.get_mut()[&trampoline]
                .frame
                .ppn()
                .as_bytes_mut()[..8]
                .copy_from_slice(code.as_flattened());
        }
        space.allocate(stack_base..STACK_TOP, Flags::R | Flags::W)?;
        for (_, page) in space
            .pages
            .get_mut()
            .range_mut(VirtAddr(stack_base).floor()..VirtAddr(STACK_TOP).floor())
        {
            page.is_stack = true;
        }
        space.recompute_all_accounting();
        let mut cursor = STACK_TOP;
        let mut words = Vec::new();
        let random = super::runtime::startup_bytes();
        cursor -= random.len();
        space.write(cursor, &random)?;
        let random_addr = cursor;
        cursor = cursor
            .checked_sub(name.len() + 1)
            .filter(|p| *p >= stack_base)
            .ok_or(E2BIG)?;
        space.write(cursor, name.as_bytes())?;
        let execfn = cursor;
        words.push(argv.len());
        for group in [argv, env] {
            for arg in group {
                cursor = cursor
                    .checked_sub(arg.len() + 1)
                    .filter(|p| *p >= stack_base)
                    .ok_or(E2BIG)?;
                space.write(cursor, arg).map_err(|_| E2BIG)?;
                words.push(cursor);
            }
            words.push(0);
        }
        if image.phdr != 0 {
            words.extend([3, image.phdr, 4, image.phent, 5, image.phnum]);
        }
        words.extend([25, random_addr]);
        words.extend([
            6,
            PAGE_SIZE,
            7,
            loader_base,
            9,
            image.entry,
            11,
            exec_creds.uid as usize,
            12,
            exec_creds.euid as usize,
            13,
            exec_creds.gid as usize,
            14,
            exec_creds.egid as usize,
            16,
            crate::hal::USER_HWCAP,
            17,
            100,
            23,
            usize::from(exec_creds.euid != exec_creds.uid || exec_creds.egid != exec_creds.gid),
            31,
            execfn,
            0,
            0,
        ]);
        let sp = cursor.checked_sub(words.len() * 8).ok_or(E2BIG)? & !15;
        if sp < stack_base {
            return Err(E2BIG);
        }
        for (i, word) in words.iter().enumerate() {
            space.write(sp + i * 8, &word.to_le_bytes())?;
        }
        // 新写入的可执行物理页将在同一 hart 取指。
        crate::hal::sync_instruction_cache();
        Ok((space, UserContext::new(entry, sp)))
    }

    fn is_growable_stack_page(&self, vpn: VirtPageNum, limit: usize) -> bool {
        let address = vpn.start_addr().0;
        let max_bytes = limit.min(STACK_CAPACITY).next_multiple_of(PAGE_SIZE);
        let floor = STACK_TOP.saturating_sub(max_bytes);
        address >= floor
            && address < STACK_TOP
            && !self.has_page(vpn)
            && self.anon_flags(vpn).is_none()
    }

    fn ensure_stack_page_with_limit(
        &self,
        vpn: VirtPageNum,
        limit: usize,
        privileged: bool,
    ) -> bool {
        if !self.is_growable_stack_page(vpn, limit)
            || self.user_virtual_bytes() + PAGE_SIZE > self.rlimit_cur(RLIMIT_AS)
            || (self.def_locked
                && !privileged
                && self.locked_bytes_usize() + PAGE_SIZE > self.rlimit_cur(RLIMIT_MEMLOCK))
        {
            return false;
        }
        let Ok(frame) = PageFrame::zeroed() else {
            return false;
        };
        let flags = Flags::R | Flags::W;
        if !self
            .table
            .borrow_mut()
            .map(vpn, frame.ppn(), frame.pte_flags(flags) | Flags::U)
        {
            self.table.borrow_mut().prune_user_path(vpn);
            return false;
        }
        self.pages.borrow_mut().insert(
            vpn,
            Page {
                frame,
                flags,
                text_reloc: false,
                relocation_pending: false,
                locked: self.def_locked,
                is_stack: true,
            },
        );
        self.apply_accounting_delta(
            (0, 0, 0),
            (PAGE_SIZE, 0, PAGE_SIZE * usize::from(self.def_locked)),
        );
        true
    }

    pub fn check(&self, addr: usize, len: usize, writable: bool) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= USER_END)
            .ok_or(EFAULT)?;
        let flags = if writable { Flags::W } else { Flags::R };
        let limit = self.stack_limit.get()[0];
        let pages = addr / PAGE_SIZE..end.div_ceil(PAGE_SIZE);
        // 第一阶段：只读预检整段区间，确认所有页均合法后才按需补懒匿名页/栈页，避免跨界非法区间产生副作用。
        let mut need_anon = false;
        let mut need_stack_growth = false;
        for n in pages.clone() {
            let vpn = VirtPageNum(n);
            let hit = {
                let map = self.pages.borrow();
                map.get(&vpn)
                    .map(|p| p.flags.contains(flags) && p.frame.present())
            };
            match hit {
                Some(true) => {}
                Some(false) => return Err(EFAULT),
                None if self.anon_flags(vpn).is_some() => {
                    let Some(af) = self.anon_flags(vpn) else {
                        return Err(EFAULT);
                    };
                    if !af.contains(flags) {
                        return Err(EFAULT);
                    }
                    need_anon = true;
                }
                None if self.is_growable_stack_page(vpn, limit) => {
                    need_stack_growth = true;
                }
                None => return Err(EFAULT),
            }
        }
        if need_anon {
            for n in pages.clone() {
                let vpn = VirtPageNum(n);
                if self.anon_flags(vpn).is_some() && !self.materialize_anon_page(vpn, flags)? {
                    return Err(EFAULT);
                }
            }
        }
        if need_stack_growth {
            for n in pages.clone() {
                let vpn = VirtPageNum(n);
                if !self.has_page(vpn)
                    && !self.ensure_stack_page_with_limit(vpn, limit, self.privileged.get())
                {
                    return Err(EFAULT);
                }
            }
        }
        // 文件偏移、管道数据和新描述符在用户缓冲区可写后才能交付。
        if writable {
            for n in pages {
                self.resolve_write(VirtPageNum(n))?;
            }
        }
        Ok(())
    }

    /// 校验 `[addr, addr + len)` 内所有页均已映射（含 `PROT_NONE` 与未触碰匿名页），不触发扩栈。
    pub fn check_mapped(&self, addr: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= SIGNAL_RETURN)
            .ok_or(ENOMEM)?;
        let start = addr & !(PAGE_SIZE - 1);
        let end_aligned = end.checked_next_multiple_of(PAGE_SIZE).ok_or(ENOMEM)?;
        if !self.is_range_covered(start, end_aligned) {
            return Err(ENOMEM);
        }
        Ok(())
    }

    /// 将 `[addr, addr + len)` 内非 `PROT_NONE` 的未触碰匿名页提前落入物理页帧，供 `MADV_WILLNEED` 使用。
    pub fn populate_anon(&self, addr: usize, len: usize) -> Result<()> {
        self.check_mapped(addr, len)?;
        if len == 0 {
            return Ok(());
        }
        let end = addr + len;
        let first = addr / PAGE_SIZE;
        let last = end.div_ceil(PAGE_SIZE);
        for n in first..last {
            let vpn = VirtPageNum(n);
            if self.anon_flags(vpn).is_some_and(|f| !f.is_empty()) {
                let _ = self.materialize_anon_page(vpn, Flags::empty())?;
            }
        }
        Ok(())
    }

    /// 按 Linux `mincore(2)` 语义报告 `[addr, addr + len)` 中每页是否已常驻物理页帧。
    pub fn mincore(&self, addr: usize, len: usize, vec_ptr: usize) -> Result<()> {
        if !addr.is_multiple_of(PAGE_SIZE) {
            return Err(EINVAL);
        }
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= SIGNAL_RETURN)
            .ok_or(ENOMEM)?;
        if len == 0 {
            return Ok(());
        }
        let end_aligned = end.checked_next_multiple_of(PAGE_SIZE).ok_or(ENOMEM)?;
        if !self.is_range_covered(addr, end_aligned) {
            return Err(ENOMEM);
        }
        let count = (end_aligned - addr) / PAGE_SIZE;
        let mut out = Vec::new();
        out.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        let pages = self.pages.borrow();
        let first = addr / PAGE_SIZE;
        for i in 0..count {
            let vpn = VirtPageNum(first + i);
            let resident = pages.get(&vpn).is_some_and(|p| p.frame.present());
            out.push(u8::from(resident));
        }
        drop(pages);
        self.write(vec_ptr, &out)
    }

    pub fn finish_relocation(&mut self, address: usize) -> bool {
        let vpn = VirtAddr(address).floor();
        let Some(page) = self.pages.get_mut().get_mut(&vpn) else {
            return false;
        };
        if !page.relocation_pending {
            return false;
        }
        page.relocation_pending = false;
        page.flags = Flags::R | Flags::X;
        assert!(
            self.table
                .get_mut()
                .map(vpn, page.frame.ppn(), page.flags | Flags::U)
        );
        // 解释器刚写过数据/重定位，重新取指前保证本 hart I/D 可见。
        crate::hal::sync_instruction_cache();
        true
    }

    pub fn read(&self, addr: usize, dst: &mut [u8]) -> Result<()> {
        self.check(addr, dst.len(), false)?;
        self.table
            .borrow()
            .copy_from_user(addr, dst)
            .map_err(|_| EFAULT)
    }

    pub fn write(&self, addr: usize, src: &[u8]) -> Result<()> {
        self.check(addr, src.len(), true)?;
        self.table
            .borrow()
            .copy_to_user(addr, src)
            .map_err(|_| EFAULT)
    }

    fn resolve_write(&self, vpn: VirtPageNum) -> Result<bool> {
        let Some((_, flags)) = self.table.borrow().translate_va(vpn.start_addr()) else {
            return Ok(false);
        };
        if flags.contains(Flags::W) {
            return Ok(false);
        }
        let pages = self.pages.borrow();
        let p = pages.get(&vpn).ok_or(EFAULT)?;
        if !p.flags.contains(Flags::W) || !p.frame.present() {
            return Ok(false);
        }
        p.frame.make_private()?;
        assert!(
            self.table
                .borrow_mut()
                .map(vpn, p.frame.ppn(), p.flags | Flags::U)
        );
        Ok(true)
    }

    pub fn futex_key(&self, addr: usize, private: bool) -> Result<super::futex::Key> {
        use super::futex::Key;
        if !addr.is_multiple_of(4) {
            return Err(EINVAL);
        }
        self.check(addr, 4, false)?;
        let va = VirtAddr(addr);
        let pages = self.pages.borrow();
        let page = pages.get(&va.floor()).ok_or(EFAULT)?;
        if !private {
            match &page.frame {
                PageFrame::Shared { page, .. } => {
                    return Ok(Key::File(page.clone(), va.page_offset()));
                }
                PageFrame::SharedAnon(frame, _) => {
                    return Ok(Key::Anonymous(frame.clone(), va.page_offset()));
                }
                _ => {}
            }
        }
        Ok(Key::Local(self as *const Self as usize, addr))
    }

    pub fn write_fault(&self, address: usize) -> bool {
        address < USER_END
            && self
                .resolve_write(VirtAddr(address).floor())
                .unwrap_or(false)
    }

    pub fn anon_fault(&self, address: usize, instruction: bool, load: bool, store: bool) -> bool {
        if address >= USER_END {
            return false;
        }
        let required = if instruction {
            Flags::X
        } else if store {
            Flags::W
        } else if load {
            Flags::R
        } else {
            return false;
        };
        self.materialize_anon_page(VirtAddr(address).floor(), required)
            .unwrap_or(false)
    }

    pub fn grow_stack(&mut self, address: usize, limit: usize, privileged: bool) -> bool {
        self.ensure_stack_page_with_limit(VirtAddr(address).floor(), limit, privileged)
    }

    pub fn map_shared_frames(
        &mut self,
        hint: usize,
        fixed: bool,
        writable: bool,
        frames: &[Rc<FrameTracker>],
    ) -> Result<usize> {
        let len = frames.len().checked_mul(PAGE_SIZE).ok_or(ENOMEM)?;
        let prot = if writable { 3 } else { 1 };
        let options = if fixed {
            super::abi::MAP_SHARED | super::abi::MAP_FIXED_NOREPLACE
        } else {
            super::abi::MAP_SHARED
        };
        let (range, flags) = self.mapping_range(hint, len, prot, options)?;
        if self.user_virtual_bytes() + len > self.rlimit_cur(RLIMIT_AS) {
            return Err(ENOMEM);
        }
        if self.def_locked
            && !self.privileged.get()
            && self.locked_bytes_usize() + len > self.rlimit_cur(RLIMIT_MEMLOCK)
        {
            return Err(EAGAIN);
        }
        let start = range.start;
        let region_id = next_shared_anon_id();
        for (i, frame) in frames.iter().enumerate() {
            let vpn = VirtAddr(start + i * PAGE_SIZE).floor();
            if let Err(e) =
                self.insert_frame(vpn, flags, PageFrame::SharedAnon(frame.clone(), region_id))
            {
                self.release(start..start + i * PAGE_SIZE);
                self.prune_range(start..start + (i + 1) * PAGE_SIZE);
                return Err(e);
            }
        }
        if self.def_locked {
            self.set_range_locked(range, true);
        }
        Ok(start)
    }

    pub fn take_detached_shm(&mut self) -> Vec<i32> {
        core::mem::take(&mut self.detached_shm)
    }

    pub fn record_shm_attach(&mut self, start: usize, len: usize, shmid: i32) {
        self.shm_attachments.push(ShmAttachment {
            base: start,
            ranges: alloc::vec![start..start + len],
            shmid,
        });
    }

    pub fn take_shm_attach(&mut self, start: usize) -> Option<(Vec<Range<usize>>, i32)> {
        let pos = self
            .shm_attachments
            .iter()
            .position(|att| att.base == start)?;
        let att = self.shm_attachments.swap_remove(pos);
        Some((att.ranges, att.shmid))
    }

    pub fn unmap_shm_ranges(&mut self, ranges: &[Range<usize>]) {
        for r in ranges {
            self.release(r.clone());
            self.prune_range(r.clone());
        }
    }

    pub fn shm_attached_ids(&self) -> Vec<i32> {
        self.shm_attachments.iter().map(|att| att.shmid).collect()
    }

    pub fn drain_shm_attachments(&mut self) -> Vec<i32> {
        core::mem::take(&mut self.shm_attachments)
            .into_iter()
            .map(|att| att.shmid)
            .collect()
    }

    pub fn string(&self, addr: usize, limit: usize) -> Result<String> {
        String::from_utf8(self.c_bytes(addr, limit)?).map_err(|_| EINVAL)
    }

    fn c_bytes(&self, addr: usize, limit: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut buf = [0u8; 128];
        while bytes.len() < limit {
            let at = addr.checked_add(bytes.len()).ok_or(EFAULT)?;
            let count = (limit - bytes.len())
                .min(PAGE_SIZE - VirtAddr(at).page_offset())
                .min(buf.len());
            self.read(at, &mut buf[..count])?;
            if let Some(n) = buf[..count].iter().position(|b| *b == 0) {
                bytes.extend_from_slice(&buf[..n]);
                return Ok(bytes);
            }
            bytes.extend_from_slice(&buf[..count]);
        }
        Err(ENAMETOOLONG)
    }

    pub fn strings(&self, base: usize, budget: &mut usize) -> Result<Vec<Vec<u8>>> {
        let mut values = Vec::new();
        if base == 0 {
            return Ok(values);
        }
        let mut at = base;
        loop {
            let mut ptr = [0; 8];
            self.read(at, &mut ptr)?;
            let addr = usize::from_le_bytes(ptr);
            if addr == 0 {
                return Ok(values);
            }
            let text = self
                .c_bytes(addr, ARG_MAX.saturating_sub(*budget))
                .map_err(|e| if e == ENAMETOOLONG { E2BIG } else { e })?;
            *budget += text.len() + 9;
            if *budget > ARG_MAX {
                return Err(E2BIG);
            }
            values.push(text);
            at = at.checked_add(8).ok_or(EFAULT)?;
        }
    }

    fn allocate(&mut self, range: Range<usize>, flags: Flags) -> Result<()> {
        if self.range_overlaps_anon(range.start, range.end) {
            return Err(EINVAL);
        }
        let first = range.start / PAGE_SIZE;
        let end = range.end.div_ceil(PAGE_SIZE);
        if end - first > mm::available_frames() {
            return Err(ENOMEM);
        }
        for n in first..end {
            if let Err(e) = self.insert(VirtPageNum(n), flags) {
                self.release(first * PAGE_SIZE..n * PAGE_SIZE);
                self.prune_range(first * PAGE_SIZE..(n + 1) * PAGE_SIZE);
                return Err(e);
            }
        }
        Ok(())
    }

    fn prune_range(&mut self, range: Range<usize>) {
        // 每个叶表覆盖 512 页。无效 PTE 也可能是保留给 PROT_NONE / EOF 的逻辑映射。
        if range.is_empty() {
            return;
        }
        for block in
            (range.start / PAGE_SIZE / 512)..=(range.end.saturating_sub(1) / PAGE_SIZE / 512)
        {
            let first = block * 512;
            let pages = self.pages.get_mut();
            if pages
                .range(VirtPageNum(first)..VirtPageNum(first + 512))
                .next()
                .is_none()
            {
                self.table.get_mut().prune_user_path(VirtPageNum(first));
            }
        }
    }

    fn trim_shm_attachments(&mut self, range: Range<usize>) {
        let mut idx = 0;
        while idx < self.shm_attachments.len() {
            let att = &mut self.shm_attachments[idx];
            let mut next = Vec::new();
            for r in att.ranges.drain(..) {
                if r.end <= range.start || r.start >= range.end {
                    next.push(r);
                } else {
                    if r.start < range.start {
                        next.push(r.start..range.start);
                    }
                    if range.end < r.end {
                        next.push(range.end..r.end);
                    }
                }
            }
            if next.is_empty() {
                let removed = self.shm_attachments.swap_remove(idx);
                self.detached_shm.push(removed.shmid);
            } else {
                att.ranges = next;
                idx += 1;
            }
        }
    }

    fn release(&mut self, range: Range<usize>) {
        self.trim_shm_attachments(range.clone());
        let aligned_start = range.start & !(PAGE_SIZE - 1);
        let aligned_end = range.end.next_multiple_of(PAGE_SIZE);
        let before = self.range_accounting(aligned_start..aligned_end);
        self.apply_accounting_delta(before, (0, 0, 0));
        self.remove_anon_range_reserved(aligned_start..aligned_end);
        let lo = VirtPageNum(range.start / PAGE_SIZE);
        let hi = VirtPageNum(range.end.div_ceil(PAGE_SIZE));
        while let Some(&vpn) = self.pages.get_mut().range(lo..hi).next().map(|(k, _)| k) {
            self.pages.get_mut().remove(&vpn);
            if self
                .table
                .get_mut()
                .translate_va(vpn.start_addr())
                .is_some()
            {
                assert!(self.table.get_mut().unmap(vpn));
            }
        }
    }

    pub fn brk(&mut self, requested: usize, privileged: bool) -> usize {
        if (self.heap_base..MMAP_END).contains(&requested) {
            let old = self.brk.next_multiple_of(PAGE_SIZE);
            let new = requested.next_multiple_of(PAGE_SIZE);
            if new > old {
                let delta = new - old;
                if self.user_virtual_bytes().saturating_add(delta) > self.rlimit_cur(RLIMIT_AS)
                    || self.user_data_bytes().saturating_add(delta) > self.rlimit_cur(RLIMIT_DATA)
                    || (self.def_locked
                        && !privileged
                        && self.locked_bytes_usize() + delta > self.rlimit_cur(RLIMIT_MEMLOCK))
                    || self.allocate(old..new, Flags::R | Flags::W).is_err()
                {
                    return self.brk;
                }
                if self.def_locked {
                    self.set_range_locked(old..new, true);
                }
            } else if new < old {
                if self.lazy_anon.get_mut().try_reserve(1).is_err() {
                    return self.brk;
                }
                self.release(new..old);
                self.prune_range(new..old);
            }
            self.brk = requested;
        }
        self.brk
    }

    fn mapping_range(
        &self,
        hint: usize,
        len: usize,
        prot: usize,
        options: usize,
    ) -> Result<(Range<usize>, Flags)> {
        if prot & 6 == 6 {
            return Err(EACCES);
        }
        if len == 0 || prot & !7 != 0 {
            return Err(EINVAL);
        }
        let len = len.checked_next_multiple_of(PAGE_SIZE).ok_or(ENOMEM)?;
        let floor = self.brk.next_multiple_of(PAGE_SIZE).max(USER_MIN);
        let free = |lo: usize, hi: usize| {
            let page_hit = self
                .pages
                .borrow()
                .range(VirtPageNum(lo / PAGE_SIZE)..VirtPageNum(hi.div_ceil(PAGE_SIZE)))
                .next()
                .is_some();
            !page_hit && !self.range_overlaps_anon(lo, hi)
        };
        let fixed = options & (super::abi::MAP_FIXED | super::abi::MAP_FIXED_NOREPLACE) != 0;
        if fixed
            && (!hint.is_multiple_of(PAGE_SIZE)
                || hint < USER_MIN
                || hint.checked_add(len).is_none_or(|end| end > SIGNAL_RETURN))
        {
            return Err(EINVAL);
        }
        if options & super::abi::MAP_FIXED_NOREPLACE != 0 && !free(hint, hint + len) {
            return Err(EEXIST);
        }
        let hint = hint & !(PAGE_SIZE - 1);
        let mut top = MMAP_END;
        let addr = if fixed
            || hint >= floor
                && hint
                    .checked_add(len)
                    .is_some_and(|end| end <= top && free(hint, end))
        {
            hint
        } else {
            let pages = self.pages.borrow();
            let areas = self.lazy_anon.borrow();
            let mut ai = areas.len();
            loop {
                let next_page =
                    pages
                        .range(..VirtPageNum(top / PAGE_SIZE))
                        .next_back()
                        .map(|(&vpn, _)| {
                            let lo = vpn.start_addr().0;
                            (lo, lo + PAGE_SIZE)
                        });
                let next_area = loop {
                    if ai == 0 {
                        break None;
                    }
                    let r = &areas[ai - 1].range;
                    if r.start >= top {
                        ai -= 1;
                        continue;
                    }
                    break Some((r.start, r.end.min(top)));
                };
                let occ = match (next_page, next_area) {
                    (Some(p), Some(a)) => {
                        if p.1 >= a.1 {
                            Some(p)
                        } else {
                            ai -= 1;
                            Some(a)
                        }
                    }
                    (Some(p), None) => Some(p),
                    (None, Some(a)) => {
                        ai -= 1;
                        Some(a)
                    }
                    (None, None) => None,
                };
                let Some((occ_lo, occ_hi)) = occ else {
                    break;
                };
                if occ_hi <= floor || top - occ_hi >= len {
                    break;
                }
                top = occ_lo;
            }
            top.checked_sub(len)
                .filter(|lo| *lo >= floor)
                .ok_or(ENOMEM)?
        };
        let mut flags = Flags::empty();
        if prot & 3 != 0 {
            flags |= Flags::R;
        }
        if prot & 2 != 0 {
            flags |= Flags::W;
        }
        if prot & 4 != 0 {
            flags |= Flags::X;
        }
        Ok((addr..addr + len, flags))
    }

    pub fn mmap(
        &mut self,
        maps: &FileMappings,
        file: Option<&Arc<OpenFileDescription>>,
        args: [usize; 6],
        privileged: bool,
    ) -> Result<usize> {
        use super::abi::*;
        let [hint, len, prot, options, _, offset] = args;
        let shared = options & MAP_TYPE == MAP_SHARED;
        if (!shared && options & MAP_TYPE != MAP_PRIVATE)
            || options
                & !(MAP_TYPE
                    | MAP_FIXED
                    | MAP_FIXED_NOREPLACE
                    | MAP_DENYWRITE
                    | MAP_ANONYMOUS
                    | MAP_STACK
                    | MAP_NORESERVE)
                != 0
        {
            return Err(EOPNOTSUPP);
        }
        let (range, flags) = self.mapping_range(hint, len, prot, options)?;
        let (size, may_write) = if let Some(f) = file {
            if !offset.is_multiple_of(PAGE_SIZE)
                || offset
                    .checked_add(range.len())
                    .is_none_or(|n| n > i64::MAX as usize)
            {
                return Err(EINVAL);
            }
            if f.kind() != NodeKind::RegularFile {
                return Err(ENODEV);
            }
            let may_write = f.flags().contains(OpenFlags::RDWR);
            if f.flags().contains(OpenFlags::WRONLY) || (shared && prot & 2 != 0 && !may_write) {
                return Err(EACCES);
            }
            (f.stat().map_err(FsError::to_errno)?.size, may_write)
        } else {
            (0, false)
        };
        let replaced = self.range_accounting(range.clone());
        let next_virtual = self.user_virtual_bytes() - replaced.0 + range.len();
        if next_virtual > self.rlimit_cur(RLIMIT_AS) {
            return Err(ENOMEM);
        }
        if !shared && Self::is_anon_data(flags) {
            let next_data = self.user_data_bytes() - replaced.1 + range.len();
            if next_data > self.rlimit_cur(RLIMIT_DATA) {
                return Err(ENOMEM);
            }
        }
        if self.def_locked && !privileged {
            let next_locked = self.locked_bytes_usize() - replaced.2 + range.len();
            if next_locked > self.rlimit_cur(RLIMIT_MEMLOCK) {
                return Err(EAGAIN);
            }
        }
        let start = range.start;
        // 私有匿名映射采用按需缺页分配：仅登记区间元数据，首次触碰时逐页分配零页。
        if file.is_none() && !shared && !self.eager_lock(self.def_locked, flags) {
            self.lazy_anon
                .get_mut()
                .try_reserve(2)
                .map_err(|_| ENOMEM)?;
            self.sync_range(start, range.len(), true)?;
            self.release(range.clone());
            self.prune_range(range.clone());
            self.insert_anon_area_reserved(AnonArea {
                range: range.clone(),
                flags,
                locked: self.def_locked,
                is_stack: false,
            });
            self.apply_accounting_delta((0, 0, 0), self.range_accounting(range));
            return Ok(start);
        }
        let count = range.len() / PAGE_SIZE;
        if count > mm::available_frames() && file.is_none() {
            return Err(ENOMEM);
        }
        let mut staged = Vec::new();
        staged.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        self.lazy_anon
            .get_mut()
            .try_reserve(1)
            .map_err(|_| ENOMEM)?;
        let shared_anon_id = if file.is_none() && shared {
            next_shared_anon_id()
        } else {
            0
        };
        for addr in range.clone().step_by(PAGE_SIZE) {
            let vpn = VirtAddr(addr).floor();
            let frame = if let Some(f) = file {
                let page = maps.acquire(f, (offset + (addr - start)) as u64, size)?;
                if shared {
                    PageFrame::Shared { page, may_write }
                } else {
                    PageFrame::FilePrivate {
                        page,
                        copy: RefCell::default(),
                    }
                }
            } else if shared {
                PageFrame::SharedAnon(Rc::new(mm::alloc_frame().ok_or(ENOMEM)?), shared_anon_id)
            } else {
                PageFrame::zeroed()?
            };
            staged.push((
                vpn,
                Page {
                    flags,
                    frame,
                    text_reloc: false,
                    relocation_pending: false,
                    locked: self.def_locked,
                    is_stack: false,
                },
            ));
        }
        // 页帧、Vec 容量和中间页表已经就绪。即使前面的分配或写回失败，旧映射仍在。
        self.sync_range(start, range.len(), true)?;
        for &(vpn, _) in &staged {
            if !self.table.get_mut().prepare_user_leaf(vpn) {
                self.prune_range(start..vpn.start_addr().0 + PAGE_SIZE);
                return Err(ENOMEM);
            }
        }
        self.release(range.clone());
        for (vpn, p) in staged {
            if !flags.is_empty() && p.frame.present() {
                assert!(self.table.get_mut().map(
                    vpn,
                    p.frame.ppn(),
                    p.frame.pte_flags(flags) | Flags::U
                ));
            }
            self.pages.get_mut().insert(vpn, p);
        }
        self.apply_accounting_delta((0, 0, 0), self.range_accounting(range));
        if flags.contains(Flags::X) {
            crate::hal::sync_instruction_cache();
        }
        Ok(start)
    }

    /// 截断/增长会改变 EOF 后整页的可访问性。在本地址空间重新进入用户态前更新 PTE。
    pub fn refresh_files(&mut self, revision: u64) {
        if revision == self.file_revision {
            return;
        }
        for (&vpn, p) in self.pages.get_mut().iter() {
            if let PageFrame::Shared { page, .. } | PageFrame::FilePrivate { page, .. } = &p.frame {
                let want = page.present() && !p.flags.is_empty();
                let mapped = self
                    .table
                    .get_mut()
                    .translate_va(vpn.start_addr())
                    .is_some();
                if want && !mapped {
                    assert!(self.table.get_mut().map(
                        vpn,
                        p.frame.ppn(),
                        p.frame.pte_flags(p.flags) | Flags::U
                    ));
                }
                if !want && mapped {
                    assert!(self.table.get_mut().unmap(vpn));
                }
            }
        }
        self.file_revision = revision;
    }

    pub fn past_file_end(&self, address: usize) -> bool {
        self.pages
            .borrow()
            .get(&VirtAddr(address).floor())
            .is_some_and(|p| !p.frame.present())
    }

    pub fn sync_range(&self, addr: usize, len: usize, holes_ok: bool) -> Result<()> {
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= USER_END)
            .ok_or(EINVAL)?;
        if !addr.is_multiple_of(PAGE_SIZE) {
            return Err(EINVAL);
        }
        let first = addr / PAGE_SIZE;
        let last = end.div_ceil(PAGE_SIZE);
        let end_aligned = last * PAGE_SIZE;
        if !holes_ok && !self.is_range_covered(addr, end_aligned) {
            return Err(ENOMEM);
        }
        let pages = self.pages.borrow();
        for (_, p) in pages.range(VirtPageNum(first)..VirtPageNum(last)) {
            if let PageFrame::Shared { page, .. } = &p.frame {
                page.flush()?;
            }
        }
        Ok(())
    }

    fn eager_lock(&self, locked: bool, flags: Flags) -> bool {
        locked && !self.def_lock_onfault && !flags.is_empty()
    }

    fn lock_range(addr: usize, len: usize) -> Result<Range<usize>> {
        let start = addr & !(PAGE_SIZE - 1);
        let aligned_len = len
            .checked_add(addr & (PAGE_SIZE - 1))
            .and_then(|n| n.checked_next_multiple_of(PAGE_SIZE))
            .ok_or(EINVAL)?;
        let end = start
            .checked_add(aligned_len)
            .filter(|&end| end <= SIGNAL_RETURN)
            .ok_or(ENOMEM)?;
        Ok(start..end)
    }

    fn set_range_locked(&mut self, range: Range<usize>, locked: bool) {
        let before = self.range_accounting(range.clone());
        for (_, page) in self
            .pages
            .get_mut()
            .range_mut(VirtAddr(range.start).floor()..VirtAddr(range.end).floor())
        {
            page.locked = locked;
        }
        self.update_anon_range_reserved(range.clone(), None, Some(locked));
        self.apply_accounting_delta(before, self.range_accounting(range));
    }

    fn populate_locked_range(&self, range: Range<usize>, ignore_prot_none: bool) -> Result<()> {
        let mut vpn = VirtAddr(range.start).floor();
        let end = VirtAddr(range.end).floor();
        while vpn < end {
            if let Some(flags) = self.anon_flags(vpn) {
                if flags.is_empty() {
                    if !ignore_prot_none {
                        return Err(ENOMEM);
                    }
                } else {
                    self.materialize_anon_page(vpn, Flags::empty())?;
                }
            } else {
                let (present, copy) = {
                    let pages = self.pages.borrow();
                    pages.get(&vpn).map_or((false, false), |page| {
                        (
                            !page.flags.is_empty() && page.frame.present(),
                            page.flags.contains(Flags::W) && page.frame.needs_copy(),
                        )
                    })
                };
                if !present {
                    if !ignore_prot_none {
                        return Err(ENOMEM);
                    }
                } else if copy {
                    self.resolve_write(vpn)?;
                }
            }
            vpn.0 += 1;
        }
        Ok(())
    }

    pub fn mlock_range(
        &mut self,
        addr: usize,
        len: usize,
        flags: usize,
        privileged: bool,
    ) -> Result<()> {
        if flags & !MLOCK_ONFAULT != 0 {
            return Err(EINVAL);
        }
        let limit = self.rlimit_cur(RLIMIT_MEMLOCK);
        if !privileged && limit == 0 {
            return Err(EPERM);
        }
        if len == 0 {
            return Ok(());
        }
        let range = Self::lock_range(addr, len)?;
        if !self.is_range_covered(range.start, range.end) {
            return Err(ENOMEM);
        }
        let newly_locked = range.len() - self.range_locked_bytes(range.clone());
        if !privileged && self.locked_bytes_usize() + newly_locked > limit {
            return Err(ENOMEM);
        }
        self.lazy_anon
            .get_mut()
            .try_reserve(2)
            .map_err(|_| ENOMEM)?;
        self.set_range_locked(range.clone(), true);
        if flags & MLOCK_ONFAULT == 0 {
            self.populate_locked_range(range, false)?;
        }
        Ok(())
    }

    pub fn munlock_range(&mut self, addr: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let range = Self::lock_range(addr, len)?;
        if !self.is_range_covered(range.start, range.end) {
            return Err(ENOMEM);
        }
        self.lazy_anon
            .get_mut()
            .try_reserve(2)
            .map_err(|_| ENOMEM)?;
        self.set_range_locked(range, false);
        Ok(())
    }

    fn set_all_locked(&mut self, locked: bool) {
        for (_, page) in self
            .pages
            .get_mut()
            .range_mut(..VirtAddr(SIGNAL_RETURN).floor())
        {
            page.locked = locked;
        }
        let areas = self.lazy_anon.get_mut();
        for area in areas.iter_mut() {
            area.locked = locked;
        }
        Self::coalesce_anon_areas(areas);
        self.locked_bytes.store(
            if locked {
                self.virtual_bytes.get() as u64
            } else {
                0
            },
            Ordering::Relaxed,
        );
    }

    pub fn mlockall(&mut self, flags: usize, privileged: bool) -> Result<()> {
        if flags == 0
            || flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0
            || flags == MCL_ONFAULT
        {
            return Err(EINVAL);
        }
        let limit = self.rlimit_cur(RLIMIT_MEMLOCK);
        if !privileged && limit == 0 {
            return Err(EPERM);
        }
        let current = flags & MCL_CURRENT != 0;
        if current && !privileged && self.user_virtual_bytes() > limit {
            return Err(ENOMEM);
        }
        self.def_locked = flags & MCL_FUTURE != 0;
        self.def_lock_onfault = self.def_locked && flags & MCL_ONFAULT != 0;
        if current {
            self.set_all_locked(true);
            if flags & MCL_ONFAULT == 0 {
                self.populate_all_locked()?;
            }
        }
        Ok(())
    }

    fn populate_all_locked(&self) -> Result<()> {
        let end = VirtAddr(SIGNAL_RETURN).floor();
        // 分别遍历实体页和懒区间，跳过地址空洞。
        let mut next = VirtPageNum(0);
        loop {
            let vpn = self
                .pages
                .borrow()
                .range(next..end)
                .next()
                .map(|(&vpn, _)| vpn);
            let Some(vpn) = vpn else { break };
            let addr = vpn.start_addr().0;
            self.populate_locked_range(addr..addr + PAGE_SIZE, true)?;
            next = VirtPageNum(vpn.0 + 1);
        }
        let mut start = 0;
        loop {
            let range = {
                let areas = self.lazy_anon.borrow();
                let i = areas.partition_point(|area| area.range.end <= start);
                areas.get(i).map(|area| (area.range.clone(), area.flags))
            };
            let Some((range, flags)) = range else { break };
            start = range.end;
            if !flags.is_empty() {
                self.populate_locked_range(range, true)?;
            }
        }
        Ok(())
    }

    pub fn munlockall(&mut self) {
        self.def_locked = false;
        self.def_lock_onfault = false;
        if self.locked_bytes_usize() != 0 {
            self.set_all_locked(false);
        }
    }

    pub fn munmap(&mut self, addr: usize, len: usize) -> Result<()> {
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= USER_END)
            .ok_or(EINVAL)?;
        if !addr.is_multiple_of(PAGE_SIZE) || len == 0 {
            return Err(EINVAL);
        }
        self.lazy_anon
            .get_mut()
            .try_reserve(1)
            .map_err(|_| ENOMEM)?;
        self.sync_range(addr, len, true)?;
        self.release(addr..end);
        self.prune_range(addr..end);
        Ok(())
    }

    pub fn madvise_dontneed(&mut self, addr: usize, len: usize) -> Result<()> {
        self.check_mapped(addr, len)?;
        if len == 0 {
            return Ok(());
        }
        let end = addr + len;
        let first = addr / PAGE_SIZE;
        let last = end.div_ceil(PAGE_SIZE);
        let end_aligned = last * PAGE_SIZE;
        if self.range_locked_bytes(first * PAGE_SIZE..end_aligned) != 0 {
            return Err(EINVAL);
        }
        if first >= SIGNAL_RETURN / PAGE_SIZE {
            return Ok(());
        }
        let mut to_reclaim = Vec::new();
        let mut to_zero_in_place = Vec::new();
        {
            let pages = self.pages.borrow();
            for (&vpn, p) in
                pages.range(VirtPageNum(first)..VirtPageNum(last.min(SIGNAL_RETURN / PAGE_SIZE)))
            {
                if matches!(p.frame, PageFrame::Private(_)) {
                    if !p.is_stack && !p.text_reloc && !p.relocation_pending {
                        to_reclaim.try_reserve(1).map_err(|_| ENOMEM)?;
                        to_reclaim.push((vpn, p.flags));
                    } else {
                        to_zero_in_place.try_reserve(1).map_err(|_| ENOMEM)?;
                        to_zero_in_place.push(vpn);
                    }
                }
            }
        }
        if !to_reclaim.is_empty() {
            self.lazy_anon
                .get_mut()
                .try_reserve(to_reclaim.len())
                .map_err(|_| ENOMEM)?;
        }
        let mut fresh_frames = Vec::new();
        if !to_zero_in_place.is_empty() {
            fresh_frames
                .try_reserve_exact(to_zero_in_place.len())
                .map_err(|_| ENOMEM)?;
            for _ in 0..to_zero_in_place.len() {
                fresh_frames.push(PageFrame::zeroed()?);
            }
        }
        for (vpn, flags) in to_reclaim {
            self.pages.get_mut().remove(&vpn);
            if self
                .table
                .get_mut()
                .translate_va(vpn.start_addr())
                .is_some()
            {
                assert!(self.table.get_mut().unmap(vpn));
            }
            let va = vpn.start_addr().0;
            self.insert_anon_area_reserved(AnonArea {
                range: va..va + PAGE_SIZE,
                flags,
                locked: false,
                is_stack: false,
            });
        }
        for (vpn, fresh) in to_zero_in_place.into_iter().zip(fresh_frames) {
            if let Some(p) = self.pages.get_mut().get_mut(&vpn) {
                p.frame = fresh;
                if !p.flags.is_empty() {
                    assert!(self.table.get_mut().map(
                        vpn,
                        p.frame.ppn(),
                        p.frame.pte_flags(p.flags) | Flags::U
                    ));
                }
            }
        }
        self.prune_range(addr..end_aligned);
        Ok(())
    }

    fn prepare_remap_tail(
        maps: &FileMappings,
        tail: &AnonArea,
        kind: TailKind,
    ) -> Result<Vec<(VirtPageNum, PageFrame)>> {
        let mut frames = Vec::new();
        if tail.range.is_empty() {
            return Ok(frames);
        }
        let count = tail.range.len() / PAGE_SIZE;
        let file_size = match &kind {
            TailKind::Private { lazy_locked } => {
                if !tail.locked || *lazy_locked || tail.flags.is_empty() {
                    return Ok(frames);
                }
                if count > mm::available_frames() {
                    return Err(ENOMEM);
                }
                0
            }
            TailKind::SharedAnon(_) => {
                if count > mm::available_frames() {
                    return Err(ENOMEM);
                }
                0
            }
            TailKind::SharedFile {
                file, last_offset, ..
            } => {
                if last_offset
                    .checked_add(PAGE_SIZE as u64 + tail.range.len() as u64)
                    .is_none_or(|end| end > i64::MAX as u64)
                {
                    return Err(EINVAL);
                }
                file.stat().map_err(FsError::to_errno)?.size
            }
        };
        frames.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        for (idx, addr) in tail.range.clone().step_by(PAGE_SIZE).enumerate() {
            let frame = match &kind {
                TailKind::Private { .. } => PageFrame::zeroed()?,
                TailKind::SharedAnon(rid) => {
                    PageFrame::SharedAnon(Rc::new(mm::alloc_frame().ok_or(ENOMEM)?), *rid)
                }
                TailKind::SharedFile {
                    file,
                    last_offset,
                    may_write,
                } => PageFrame::Shared {
                    page: maps.acquire(
                        file,
                        last_offset + ((idx + 1) * PAGE_SIZE) as u64,
                        file_size,
                    )?,
                    may_write: *may_write,
                },
            };
            frames.push((VirtAddr(addr).floor(), frame));
        }
        Ok(frames)
    }

    fn insert_remap_tail(&mut self, tail: AnonArea, frames: Vec<(VirtPageNum, PageFrame)>) -> bool {
        if frames.is_empty() {
            self.insert_anon_area_reserved(tail);
            return false;
        }
        for (vpn, frame) in frames {
            if !tail.flags.is_empty() && frame.present() {
                assert!(self.table.get_mut().map(
                    vpn,
                    frame.ppn(),
                    frame.pte_flags(tail.flags) | Flags::U
                ));
            }
            self.pages.get_mut().insert(
                vpn,
                Page {
                    frame,
                    flags: tail.flags,
                    locked: tail.locked,
                    is_stack: tail.is_stack,
                    text_reloc: false,
                    relocation_pending: false,
                },
            );
        }
        tail.flags.contains(Flags::X)
    }

    pub fn mremap(
        &mut self,
        maps: &FileMappings,
        [old_addr, old_size, new_size, flags, new_addr]: [usize; 5],
        privileged: bool,
    ) -> Result<usize> {
        const MREMAP_MAYMOVE: usize = 1;
        const MREMAP_FIXED: usize = 2;
        if !old_addr.is_multiple_of(PAGE_SIZE)
            || old_size == 0
            || new_size == 0
            || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0
            || (flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0)
        {
            return Err(EINVAL);
        }
        let old_len = old_size.checked_next_multiple_of(PAGE_SIZE).ok_or(ENOMEM)?;
        let new_len = new_size.checked_next_multiple_of(PAGE_SIZE).ok_or(ENOMEM)?;
        let old_end = old_addr
            .checked_add(old_len)
            .filter(|v| *v <= SIGNAL_RETURN)
            .ok_or(EFAULT)?;
        let old_first = old_addr / PAGE_SIZE;
        let old_last = old_end / PAGE_SIZE;
        let old_count = old_last - old_first;
        let new_count = new_len / PAGE_SIZE;
        // 校验旧区间完整映射并读取末尾页权限作为扩展页权限。
        if !self.is_range_covered(old_addr, old_end) {
            return Err(EFAULT);
        }
        let last_vpn = VirtPageNum(old_last - 1);
        let (tail_flags, tail_locked, tail_is_stack, tail_kind) =
            if let Some(page) = self.pages.borrow().get(&last_vpn) {
                let kind = match &page.frame {
                    PageFrame::Private(_) | PageFrame::FilePrivate { .. } => {
                        TailKind::Private { lazy_locked: false }
                    }
                    PageFrame::SharedAnon(_, rid) => TailKind::SharedAnon(*rid),
                    PageFrame::Shared { page, may_write } => TailKind::SharedFile {
                        file: page.file(),
                        last_offset: page.offset(),
                        may_write: *may_write,
                    },
                };
                (page.flags, page.locked, page.is_stack, kind)
            } else {
                let (flags, locked, is_stack) = self.anon_properties(last_vpn).ok_or(EFAULT)?;
                (
                    flags,
                    locked,
                    is_stack,
                    TailKind::Private {
                        lazy_locked: locked,
                    },
                )
            };
        let grow_locked = tail_locked;
        let tail_is_data = matches!(tail_kind, TailKind::Private { .. })
            && !tail_is_stack
            && Self::is_anon_data(tail_flags);
        let tail_area = |range| AnonArea {
            range,
            flags: tail_flags,
            locked: grow_locked,
            is_stack: tail_is_stack,
        };
        let extra_bytes = new_len.saturating_sub(old_len);
        let fixed = flags & MREMAP_FIXED != 0;
        if !fixed && new_len <= old_len {
            if new_len < old_len {
                self.lazy_anon
                    .get_mut()
                    .try_reserve(1)
                    .map_err(|_| ENOMEM)?;
                self.sync_range(old_addr + new_len, old_len - new_len, true)?;
                self.release(old_addr + new_len..old_end);
                self.prune_range(old_addr + new_len..old_end);
            }
            return Ok(old_addr);
        }
        if !fixed && new_len > old_len {
            let grow_end = old_addr.checked_add(new_len);
            let can_grow_in_place = grow_end.is_some_and(|ge| {
                ge <= MMAP_END
                    && !self.range_overlaps_anon(old_end, ge)
                    && self
                        .pages
                        .borrow()
                        .range(VirtPageNum(old_end / PAGE_SIZE)..VirtPageNum(ge / PAGE_SIZE))
                        .next()
                        .is_none()
            });
            if can_grow_in_place {
                if self.user_virtual_bytes() + extra_bytes > self.rlimit_cur(RLIMIT_AS)
                    || (tail_is_data
                        && self.user_data_bytes() + extra_bytes > self.rlimit_cur(RLIMIT_DATA))
                {
                    return Err(ENOMEM);
                }
                if grow_locked
                    && !privileged
                    && self.locked_bytes_usize() + extra_bytes > self.rlimit_cur(RLIMIT_MEMLOCK)
                {
                    return Err(EAGAIN);
                }
                let range = old_end..old_addr + new_len;
                let tail = tail_area(range.clone());
                let frames = Self::prepare_remap_tail(maps, &tail, tail_kind)?;
                if frames.is_empty() {
                    self.lazy_anon
                        .get_mut()
                        .try_reserve(1)
                        .map_err(|_| ENOMEM)?;
                }
                for &(vpn, _) in &frames {
                    if !self.table.get_mut().prepare_user_leaf(vpn) {
                        self.prune_range(old_end..vpn.start_addr().0 + PAGE_SIZE);
                        return Err(ENOMEM);
                    }
                }
                if self.insert_remap_tail(tail, frames) {
                    crate::hal::sync_instruction_cache();
                }
                self.apply_accounting_delta((0, 0, 0), self.range_accounting(range));
                return Ok(old_addr);
            }
            if flags & MREMAP_MAYMOVE == 0 {
                return Err(ENOMEM);
            }
        }
        let dst_start = if fixed {
            if !new_addr.is_multiple_of(PAGE_SIZE)
                || new_addr < USER_MIN
                || new_addr
                    .checked_add(new_len)
                    .is_none_or(|e| e > SIGNAL_RETURN)
            {
                return Err(EINVAL);
            }
            let dst_end = new_addr + new_len;
            if old_addr < dst_end && new_addr < old_end {
                return Err(EINVAL);
            }
            new_addr
        } else {
            let (range, _) = self.mapping_range(
                0,
                new_len,
                1,
                super::abi::MAP_PRIVATE | super::abi::MAP_ANONYMOUS,
            )?;
            range.start
        };
        let keep = old_count.min(new_count);
        let keep_end = old_addr + keep * PAGE_SIZE;
        let dst_range = dst_start..dst_start + new_len;
        let old_range = old_addr..old_end;
        let source = self.range_accounting(old_range.clone());
        let replaced = self.range_accounting(dst_range.clone());
        if extra_bytes > 0 {
            let next_virtual = self.user_virtual_bytes() - replaced.0 + extra_bytes;
            if next_virtual > self.rlimit_cur(RLIMIT_AS) {
                return Err(ENOMEM);
            }
            if tail_is_data {
                let next_data = self.user_data_bytes() - replaced.1 + extra_bytes;
                if next_data > self.rlimit_cur(RLIMIT_DATA) {
                    return Err(ENOMEM);
                }
            }
            if grow_locked && !privileged {
                let next_locked = self.locked_bytes_usize() - replaced.2 + extra_bytes;
                if next_locked > self.rlimit_cur(RLIMIT_MEMLOCK) {
                    return Err(EAGAIN);
                }
            }
        }
        let dst_tail = tail_area(dst_start + keep * PAGE_SIZE..dst_range.end);
        let extra_frames = Self::prepare_remap_tail(maps, &dst_tail, tail_kind)?;
        // 预先收集需平移的懒匿名子区间与实体页目标 VPN，确保所有分配先于任何破坏性修改。
        let mut moved_anon = Vec::new();
        {
            let areas = self.lazy_anon.borrow();
            let mut ai = areas.partition_point(|a| a.range.end <= old_addr);
            while ai < areas.len() && areas[ai].range.start < keep_end {
                let lo = areas[ai].range.start.max(old_addr);
                let hi = areas[ai].range.end.min(keep_end);
                moved_anon.try_reserve(1).map_err(|_| ENOMEM)?;
                moved_anon.push(AnonArea {
                    range: dst_start + (lo - old_addr)..dst_start + (hi - old_addr),
                    flags: areas[ai].flags,
                    locked: areas[ai].locked,
                    is_stack: areas[ai].is_stack,
                });
                ai += 1;
            }
        }
        let mut old_vpns = Vec::new();
        let mut moved_vpns = Vec::new();
        {
            let pages = self.pages.borrow();
            for (&vpn, _) in pages.range(VirtPageNum(old_first)..VirtPageNum(old_last)) {
                old_vpns.try_reserve(1).map_err(|_| ENOMEM)?;
                old_vpns.push(vpn);
                let va = vpn.start_addr().0;
                if va < keep_end {
                    moved_vpns.try_reserve(1).map_err(|_| ENOMEM)?;
                    moved_vpns.push(VirtAddr(dst_start + (va - old_addr)).floor());
                }
            }
        }
        let mut moved = Vec::new();
        moved
            .try_reserve_exact(moved_vpns.len())
            .map_err(|_| ENOMEM)?;
        self.lazy_anon
            .get_mut()
            .try_reserve(moved_anon.len() + 3)
            .map_err(|_| ENOMEM)?;
        // 参照 mmap 顺序：先完成旧尾部与固定目标区间的共享页写回，再为实体页分配目标叶表。
        if keep_end < old_end {
            self.sync_range(keep_end, old_end - keep_end, true)?;
        }
        if fixed {
            self.sync_range(dst_start, new_len, true)?;
        }
        let leaves = moved_vpns
            .iter()
            .copied()
            .chain(extra_frames.iter().map(|(vpn, _)| *vpn));
        for (idx, vpn) in leaves.clone().enumerate() {
            if !self.table.get_mut().prepare_user_leaf(vpn) {
                for prev in leaves.take(idx + 1) {
                    let va = prev.start_addr().0;
                    self.prune_range(va..va + PAGE_SIZE);
                }
                return Err(ENOMEM);
            }
        }
        if fixed {
            self.release(dst_start..dst_start + new_len);
        }
        // 仅裁剪被截断的旧尾部，保留区间内的 SHM 附着记录平移至 dst_start。
        if keep_end < old_end {
            self.trim_shm_attachments(keep_end..old_end);
        }
        for att in &mut self.shm_attachments {
            if (old_addr..keep_end).contains(&att.base) {
                att.base = dst_start + (att.base - old_addr);
            }
            let mut next = Vec::new();
            for r in att.ranges.drain(..) {
                if r.end <= old_addr || r.start >= keep_end {
                    next.push(r);
                } else {
                    if r.start < old_addr {
                        next.push(r.start..old_addr);
                    }
                    let lo = r.start.max(old_addr);
                    let hi = r.end.min(keep_end);
                    next.push(dst_start + (lo - old_addr)..dst_start + (hi - old_addr));
                    if r.end > keep_end {
                        next.push(keep_end..r.end);
                    }
                }
            }
            att.ranges = next;
        }
        // 从旧区间无拷贝迁出实体页并解除旧 PTE 映射。
        let mut any_exec = false;
        for vpn in old_vpns {
            let Some(p) = self.pages.get_mut().remove(&vpn) else {
                continue;
            };
            let va = vpn.start_addr().0;
            if self
                .table
                .get_mut()
                .translate_va(vpn.start_addr())
                .is_some()
            {
                assert!(self.table.get_mut().unmap(vpn));
            }
            if va < keep_end {
                let new_vpn = VirtAddr(dst_start + (va - old_addr)).floor();
                any_exec |= p.flags.contains(Flags::X);
                moved.push((new_vpn, p));
            }
        }
        for (new_vpn, p) in moved {
            if !p.flags.is_empty() && p.frame.present() {
                assert!(self.table.get_mut().map(
                    new_vpn,
                    p.frame.ppn(),
                    p.frame.pte_flags(p.flags) | Flags::U
                ));
            }
            self.pages.get_mut().insert(new_vpn, p);
        }
        // 平移懒匿名区间，并将扩展尾部按需登记为懒匿名区间。
        self.remove_anon_range_reserved(old_addr..old_end);
        for area in moved_anon {
            self.insert_anon_area_reserved(area);
        }
        any_exec |= self.insert_remap_tail(dst_tail, extra_frames);
        self.apply_accounting_delta(source, self.range_accounting(dst_range.clone()));
        self.prune_range(old_range);
        if fixed {
            self.prune_range(dst_range);
        }
        if any_exec {
            crate::hal::sync_instruction_cache();
        }
        Ok(dst_start)
    }

    pub fn protect(&mut self, addr: usize, len: usize, prot: usize) -> Result<()> {
        let text_reloc = prot & 6 == 6;
        if !addr.is_multiple_of(PAGE_SIZE) || prot & !7 != 0 {
            return Err(EINVAL);
        }
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= SIGNAL_RETURN)
            .ok_or(ENOMEM)?;
        if len == 0 {
            return Ok(());
        }
        let first = addr / PAGE_SIZE;
        let last = end.div_ceil(PAGE_SIZE);
        let end_aligned = last * PAGE_SIZE;
        if !self.is_range_covered(addr, end_aligned) {
            return Err(ENOMEM);
        }
        let has_anon = self.range_overlaps_anon(addr, end_aligned);
        if text_reloc && has_anon {
            return Err(EACCES);
        }
        let before = self.range_accounting(addr..end_aligned);
        let mut added = 0;
        for (_, p) in self
            .pages
            .get_mut()
            .range(VirtPageNum(first)..VirtPageNum(last))
        {
            if text_reloc && !p.text_reloc {
                return Err(EACCES);
            }
            if prot & 2 != 0 {
                if matches!(
                    p.frame,
                    PageFrame::Shared {
                        may_write: false,
                        ..
                    }
                ) {
                    return Err(EACCES);
                }
                if !text_reloc && Self::is_private_data_page(p) && !Self::is_page_data(p) {
                    added += PAGE_SIZE;
                }
            }
        }
        if has_anon {
            let areas = self.lazy_anon.get_mut();
            if prot & 2 != 0 {
                let i = areas.partition_point(|area| area.range.end <= addr);
                for area in areas[i..]
                    .iter()
                    .take_while(|area| area.range.start < end_aligned)
                {
                    if !area.is_stack && !Self::is_anon_data(area.flags) {
                        added += area.range.end.min(end_aligned) - area.range.start.max(addr);
                    }
                }
            }
            areas.try_reserve(2).map_err(|_| ENOMEM)?;
        }
        if added > 0 && self.user_data_bytes() + added > self.rlimit_cur(RLIMIT_DATA) {
            return Err(ENOMEM);
        }
        let mut flags = Flags::empty();
        if prot & 3 != 0 {
            flags |= Flags::R;
        }
        if prot & 2 != 0 {
            flags |= Flags::W;
        }
        if prot & 4 != 0 && !text_reloc {
            flags |= Flags::X;
        }
        let table = self.table.get_mut();
        for (&vpn, page) in self
            .pages
            .get_mut()
            .range_mut(VirtPageNum(first)..VirtPageNum(last))
        {
            page.relocation_pending = text_reloc;
            if flags.is_empty() || !page.frame.present() {
                if table.translate_va(vpn.start_addr()).is_some() {
                    assert!(table.unmap(vpn));
                }
            } else {
                assert!(table.map(
                    vpn,
                    page.frame.ppn(),
                    page.frame.pte_flags(flags) | Flags::U
                ));
            }
            page.flags = flags;
        }
        if has_anon {
            self.update_anon_range_reserved(addr..end_aligned, Some(flags), None);
        }
        self.apply_accounting_delta(before, self.range_accounting(addr..end_aligned));
        if flags.contains(Flags::X) {
            crate::hal::sync_instruction_cache();
        }
        Ok(())
    }
}

/// 在 QEMU 的实际页帧分配器和 Sv39 页表上核对私有槽位、写时复制及回收。
pub(super) fn check_user_memory() -> Result<()> {
    let before = mm::available_frames();
    {
        let mut parent = Memory::empty()?;
        let flags = Flags::R | Flags::W;
        let empty = mm::available_frames();
        assert_eq!(parent.insert(VirtPageNum(1), flags), Err(EINVAL));
        assert_eq!(empty, mm::available_frames());
        let start = USER_MIN;
        let end = start + 32 * PAGE_SIZE;
        parent.allocate(start..end, flags)?;
        let leaf = |m: &Memory, addr| {
            m.table
                .borrow()
                .translate_va(VirtAddr(addr))
                .expect("mapped page")
        };
        assert!(leaf(&parent, start).1.contains(Flags::U | Flags::W));
        assert!(
            !leaf(&parent, mm::kernel_root_ppn().start_addr().0)
                .1
                .contains(Flags::U)
        );
        let source = leaf(&parent, start).0;
        let before_fork = mm::available_frames();
        let mut child = parent.fork()?;
        // 一个根、一个中间表、一个叶表。32 个数据页此时都没有拷贝。
        assert_eq!(before_fork - mm::available_frames(), 3);
        for m in [&parent, &child] {
            let (pa, f) = leaf(m, start);
            assert_eq!(pa, source);
            assert!(f.contains(Flags::U) && !f.contains(Flags::W));
        }
        let before_write = mm::available_frames();
        child.check(start, 1, true)?;
        assert_eq!(before_write - mm::available_frames(), 1);
        let prepared = mm::available_frames();
        child.write(start, &[42])?;
        assert_eq!(mm::available_frames(), prepared);
        assert_ne!(leaf(&child, start).0, source);
        assert_eq!(
            leaf(&child, start + PAGE_SIZE).0,
            leaf(&parent, start + PAGE_SIZE).0
        );
        let mut byte = [1];
        parent.read(start, &mut byte)?;
        assert_eq!(byte, [0]);
        child.munmap(start, end - start)?;
        drop(child);
        assert_eq!(mm::available_frames(), before_fork);
        parent.write(start, &[17])?;
        assert_eq!(leaf(&parent, start).0, source);
        parent.munmap(start, end - start)?;
        assert_eq!(mm::available_frames(), empty);

        let check_accounting = |mem: &Memory| {
            let cached = (
                mem.user_virtual_bytes(),
                mem.user_data_bytes(),
                mem.locked_bytes_usize(),
            );
            assert_eq!(cached, mem.range_accounting(0..SIGNAL_RETURN));
        };
        // 验证 128 MiB 私有匿名 mmap 按需缺页分配：登记零页帧、按需具象化、madvise 回收与完整归还。
        let maps = FileMappings::default();
        let big_len = 128 * 1024 * 1024;
        let big_base = parent.mmap(
            &maps,
            None,
            [
                0,
                big_len,
                3,
                super::abi::MAP_PRIVATE | super::abi::MAP_ANONYMOUS,
                usize::MAX,
                0,
            ],
            true,
        )?;
        check_accounting(&parent);
        assert_eq!(mm::available_frames(), empty);
        assert!(parent.anon_fault(big_base, false, true, false));
        check_accounting(&parent);
        assert!(parent.anon_fault(big_base + 64 * 1024 * 1024, false, false, true));
        check_accounting(&parent);
        assert_eq!(parent.pages.borrow().len(), 2);
        parent.madvise_dontneed(big_base, big_len)?;
        check_accounting(&parent);
        assert_eq!(parent.pages.borrow().len(), 0);
        assert_eq!(mm::available_frames(), empty);
        parent.rlimits.borrow_mut()[RLIMIT_MEMLOCK] = [2 * PAGE_SIZE; 2];
        parent.mlock_range(big_base, PAGE_SIZE, 0, false)?;
        check_accounting(&parent);
        assert!(parent.has_page(VirtAddr(big_base).floor()));
        parent.mlock_range(big_base + 1, PAGE_SIZE, MLOCK_ONFAULT, false)?;
        check_accounting(&parent);
        assert_eq!(parent.locked_bytes_usize(), 2 * PAGE_SIZE);
        assert!(!parent.has_page(VirtAddr(big_base + PAGE_SIZE).floor()));
        assert_eq!(
            parent.madvise_dontneed(big_base, 2 * PAGE_SIZE),
            Err(EINVAL)
        );
        let mut child = parent.fork()?;
        check_accounting(&child);
        assert_eq!(child.locked_bytes_usize(), 0);
        child.madvise_dontneed(big_base, 2 * PAGE_SIZE)?;
        check_accounting(&child);
        drop(child);
        assert!(parent.anon_fault(big_base + PAGE_SIZE, false, true, false));
        check_accounting(&parent);
        assert_eq!(parent.locked_bytes_usize(), 2 * PAGE_SIZE);
        parent.munlock_range(big_base, PAGE_SIZE)?;
        check_accounting(&parent);
        assert_eq!(parent.locked_bytes_usize(), PAGE_SIZE);
        parent.munmap(big_base, big_len)?;
        check_accounting(&parent);
        assert_eq!(parent.locked_bytes_usize(), 0);
        assert_eq!(mm::available_frames(), empty);
    }
    assert_eq!(mm::available_frames(), before);
    crate::hal::console_write(
        "mm: user/kernel U bits, 32 shared COW pages, one private copy and reclamation PASS\n",
    );
    Ok(())
}
