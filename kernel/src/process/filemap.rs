//! 单 hart 的共享文件页。映射和 fork 引用同一物理帧；写回成功后才更新干净副本。
use super::error::*;
use crate::fs::{FsError, OpenFileDescription, OpenFlags};
use crate::mm::{self, FrameTracker, PAGE_SIZE};
use alloc::{collections::BTreeMap, rc::Rc, sync::Arc};
use core::cell::{Cell, RefCell};

type Identity = (usize, u64);
type Key = (Identity, u64);

struct State {
    clean: FrameTracker,
    valid: usize,
    // 即使最后一个 fd 关闭或路径被 unlink，映射仍持有该 inode。
    file: Arc<OpenFileDescription>,
}

impl State {
    fn clean_bytes(&mut self) -> &mut [u8; PAGE_SIZE] {
        // SAFETY: 干净副本只由 State 持有，从不映射到用户页表。
        unsafe { self.clean.ppn.as_bytes_mut() }
    }
}

pub(super) struct FilePage {
    pub frame: FrameTracker,
    offset: u64,
    state: RefCell<State>,
}

impl FilePage {
    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn file(&self) -> Arc<OpenFileDescription> {
        self.state.borrow().file.clone()
    }

    fn load(file: &Arc<OpenFileDescription>, offset: u64, size: u64) -> Result<Self> {
        let frame = mm::alloc_frame().ok_or(ENOMEM)?;
        let valid = size.saturating_sub(offset).min(PAGE_SIZE as u64) as usize;
        let clean = mm::alloc_frame().ok_or(ENOMEM)?;
        // SAFETY: 新分配的已清零页尚未发布，只用作私有副本。
        let saved = unsafe { clean.ppn.as_bytes_mut() };
        let mut done = 0;
        while done < valid {
            let n = file
                .read_at(offset + done as u64, &mut saved[done..valid])
                .map_err(FsError::to_errno)?;
            if n == 0 {
                return Err(EIO);
            }
            done += n;
        }
        // SAFETY: 新页尚未发布，此时由内核独占。
        unsafe { frame.ppn.as_bytes_mut().copy_from_slice(saved) };
        Ok(Self {
            frame,
            offset,
            state: RefCell::new(State {
                clean,
                valid,
                file: file.clone(),
            }),
        })
    }

    pub fn present(&self) -> bool {
        self.state.borrow().valid != 0
    }

    pub fn flush(&self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        if !state.file.flags().contains(OpenFlags::RDWR) {
            return Ok(());
        }
        let valid = state.valid;
        // SAFETY: 单 hart 已离开用户态；本调用只读映射帧，不跨返回用户态保留借用。
        let data = unsafe {
            core::slice::from_raw_parts(self.frame.ppn.start_addr().0 as *const u8, valid)
        };
        if data != &state.clean_bytes()[..valid] {
            if state
                .file
                .write_at(self.offset, data)
                .map_err(FsError::to_errno)?
                != valid
            {
                return Err(EIO);
            }
            state.clean_bytes()[..valid].copy_from_slice(data);
        }
        Ok(())
    }

    fn resize(&self, valid: usize) -> bool {
        let mut state = self.state.borrow_mut();
        let old = state.valid;
        if valid != old {
            let range = old.min(valid)..old.max(valid);
            // SAFETY: 单 hart 在内核态更新 EOF 边界，不保留用户页引用。
            unsafe {
                self.frame.ppn.as_bytes_mut()[range.clone()].fill(0);
            }
            state.clean_bytes()[range].fill(0);
            state.valid = valid;
        }
        (old == 0) != (valid == 0)
    }
}

/// 内核持有最后一个脏页引用，临时写回错误不会导致数据随进程退出丢失。
#[derive(Default)]
pub(super) struct FileMappings {
    pages: RefCell<BTreeMap<Key, Rc<FilePage>>>,
    revision: Cell<u64>,
}
impl FileMappings {
    pub fn revision(&self) -> u64 {
        self.revision.get()
    }

    pub fn acquire(
        &self,
        file: &Arc<OpenFileDescription>,
        offset: u64,
        size: u64,
    ) -> Result<Rc<FilePage>> {
        let key = (file.identity(), offset);
        let mut pages = self.pages.borrow_mut();
        let page = match pages.entry(key) {
            alloc::collections::btree_map::Entry::Occupied(e) => e.get().clone(),
            alloc::collections::btree_map::Entry::Vacant(e) => e
                .insert(Rc::new(FilePage::load(file, offset, size)?))
                .clone(),
        };
        if file.flags().contains(OpenFlags::RDWR) {
            page.state.borrow_mut().file = file.clone();
        }
        Ok(page)
    }

    pub fn overlay_read(&self, file: &OpenFileDescription, offset: u64, buf: &mut [u8]) {
        let id = file.identity();
        let end = offset + buf.len() as u64;
        for ((_, at), page) in self
            .pages
            .borrow()
            .range((id, offset & !(PAGE_SIZE as u64 - 1))..(id, end))
        {
            let lo = offset.max(*at);
            let hi = end.min(at.saturating_add(page.state.borrow().valid as u64));
            if hi > lo {
                let first = (lo - offset) as usize;
                let len = (hi - lo) as usize;
                // SAFETY: 用户已陷入内核，输出位于独立的内核 I/O 缓冲。
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (page.frame.ppn.start_addr().0 + (lo - at) as usize) as *const u8,
                        buf[first..].as_mut_ptr(),
                        len,
                    );
                }
            }
        }
    }

    pub fn wrote(&self, file: &OpenFileDescription, offset: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let id = file.identity();
        let end = offset + data.len() as u64;
        for ((_, at), page) in self.pages.borrow().range((id, 0)..(id, end)) {
            let new_valid = (end - at).min(PAGE_SIZE as u64) as usize;
            let valid = page.state.borrow().valid;
            if new_valid > valid && page.resize(new_valid) {
                self.revision.set(self.revision.get().wrapping_add(1));
            }
            let lo = offset.max(*at);
            let hi = end.min(at.saturating_add(PAGE_SIZE as u64));
            if hi > lo {
                let dst = (lo - at) as usize..(hi - at) as usize;
                let src = &data[(lo - offset) as usize..(hi - offset) as usize];
                // SAFETY: 单 hart，写入源是独立的内核缓冲，用户此时未执行。
                unsafe {
                    page.frame.ppn.as_bytes_mut()[dst.clone()].copy_from_slice(src);
                }
                page.state.borrow_mut().clean_bytes()[dst].copy_from_slice(src);
            }
        }
    }

    /// 将 `[start, end)` 内已映射的共享文件页清零（无共享映射时 O(log M) 直接返回）。
    pub fn zero_range(&self, file: &OpenFileDescription, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let id = file.identity();
        let page_start = start & !(PAGE_SIZE as u64 - 1);
        for ((_, at), page) in self.pages.borrow().range((id, page_start)..(id, end)) {
            let lo = start.max(*at);
            let hi = end.min(at.saturating_add(PAGE_SIZE as u64));
            if hi > lo {
                let dst = (lo - at) as usize..(hi - at) as usize;
                // SAFETY: 单 hart，用户此时未执行，清零已映射共享页对应区间。
                unsafe {
                    page.frame.ppn.as_bytes_mut()[dst.clone()].fill(0);
                }
                page.state.borrow_mut().clean_bytes()[dst].fill(0);
            }
        }
    }

    pub fn truncated(&self, file: &OpenFileDescription, size: u64) {
        let id = file.identity();
        for ((_, at), page) in self.pages.borrow().range((id, 0)..=(id, u64::MAX)) {
            if page.resize(size.saturating_sub(*at).min(PAGE_SIZE as u64) as usize) {
                self.revision.set(self.revision.get().wrapping_add(1));
            }
        }
    }

    pub fn sync_file(&self, file: &OpenFileDescription) -> Result<()> {
        let id = file.identity();
        for (_, page) in self.pages.borrow().range((id, 0)..=(id, u64::MAX)) {
            page.flush()?;
        }
        Ok(())
    }

    pub fn reap(&self) -> Result<()> {
        let mut result = Ok(());
        self.pages.borrow_mut().retain(|_, p| {
            if Rc::strong_count(p) > 1 {
                return true;
            }
            if let Err(e) = p.flush() {
                result = Err(e);
                return true;
            }
            false
        });
        result
    }
}
