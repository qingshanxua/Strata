//! One Windows overlapped request. The file and both allocations outlive
//! every operation, including cancellation and unwinding of worker threads.
use super::*;
use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    io,
    os::windows::io::AsRawHandle,
    ptr::{NonNull, null_mut},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, WAIT_TIMEOUT},
    Storage::FileSystem::{ReadFile, WriteFile},
    System::{
        IO::{
            CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED, OVERLAPPED_0,
            OVERLAPPED_0_0,
        },
        Threading::{CreateEventW, ResetEvent},
    },
};

pub(super) struct Request<'a> {
    file: &'a File,
    // Neither pointer may be invalidated, moved or borrowed while pending.
    ov: NonNull<OVERLAPPED>,
    buf: NonNull<u8>,
    layout: Layout,
    active: bool,
}
impl<'a> Request<'a> {
    pub fn new(file: &'a File, size: usize) -> Result<Self> {
        ensure!(
            size.is_multiple_of(PAGE) && size > 0 && size <= 8 << 20,
            "数据块无效"
        );
        let layout = Layout::from_size_align(size, 65536)?;
        let buf = NonNull::new(unsafe { alloc_zeroed(layout) }).context("无法为测速分配缓冲区")?;
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            let e = io::Error::last_os_error();
            unsafe { dealloc(buf.as_ptr(), layout) };
            return Err(e.into());
        }
        let ov = NonNull::from(Box::leak(Box::new(OVERLAPPED {
            hEvent: event,
            ..Default::default()
        })));
        Ok(Self {
            file,
            ov,
            buf,
            layout,
            active: false,
        })
    }
    pub fn bytes(&mut self) -> &mut [u8] {
        assert!(!self.active);
        unsafe { std::slice::from_raw_parts_mut(self.buf.as_ptr(), self.layout.size()) }
    }
    pub fn submit(&mut self, offset: u64, write: bool) -> Result<()> {
        ensure!(
            !self.active && offset.is_multiple_of(PAGE as u64),
            "请求未完成或偏移未对齐"
        );
        let len = self.layout.size() as u32;
        unsafe {
            let ev = (*self.ov.as_ptr()).hEvent;
            if ResetEvent(ev) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            self.ov.as_ptr().write(OVERLAPPED {
                hEvent: ev,
                Anonymous: OVERLAPPED_0 {
                    Anonymous: OVERLAPPED_0_0 {
                        Offset: offset as u32,
                        OffsetHigh: (offset >> 32) as u32,
                    },
                },
                ..Default::default()
            });
            let file = self.file.as_raw_handle();
            let ok = if write {
                WriteFile(file, self.buf.as_ptr(), len, null_mut(), self.ov.as_ptr())
            } else {
                ReadFile(file, self.buf.as_ptr(), len, null_mut(), self.ov.as_ptr())
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(e).context("提交无缓存 I/O 失败，请检查目录所在卷和块大小");
                }
            }
            self.active = true;
        }
        Ok(())
    }
    pub fn complete(&mut self, m: &Meter) -> Result<()> {
        ensure!(self.active, "尚未提交请求");
        let mut done = 0u32;
        loop {
            let ok = unsafe {
                GetOverlappedResultEx(
                    self.file.as_raw_handle(),
                    self.ov.as_ptr(),
                    &mut done,
                    150,
                    0,
                )
            };
            if ok != 0 {
                self.active = false;
                break;
            }
            let e = io::Error::last_os_error();
            if matches!(
                e.raw_os_error().map(|c| c as u32),
                Some(WAIT_TIMEOUT | ERROR_IO_INCOMPLETE)
            ) {
                m.check()?;
                continue;
            }
            return Err(e).context("读写临时文件失败");
        }
        ensure!(
            done as usize == self.layout.size(),
            "临时文件只完成了部分读写"
        );
        Ok(())
    }
}
impl Drop for Request<'_> {
    fn drop(&mut self) {
        unsafe {
            if self.active {
                let file = self.file.as_raw_handle();
                CancelIoEx(file, self.ov.as_ptr());
                // CancelIoEx is only a request. Wait for the terminal status
                // even if the original I/O completed before cancellation.
                let mut done = 0u32;
                while GetOverlappedResult(file, self.ov.as_ptr(), &mut done, 1) == 0
                    && io::Error::last_os_error().raw_os_error() == Some(ERROR_IO_INCOMPLETE as i32)
                {
                }
            }
            let ov = Box::from_raw(self.ov.as_ptr());
            CloseHandle(ov.hEvent);
            dealloc(self.buf.as_ptr(), self.layout);
        }
    }
}
