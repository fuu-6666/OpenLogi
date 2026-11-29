use std::fmt::{Debug, Formatter};
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::sync::Arc;

use log::{debug, error, trace, warn};
use windows::core::HRESULT;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NOT_FOUND, HANDLE, WAIT_OBJECT_0,
    WAIT_TIMEOUT
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

use crate::backend::win32::device::Device;
use crate::backend::win32::waiter::HandleWaiter;
use crate::HidResult;

const CANCEL_WAIT_MS: u32 = 1000;

#[derive(Debug)]
pub struct Readable;

#[derive(Debug)]
pub struct Writable;

#[derive(Debug)]
pub struct Feature;

pub struct IoBuffer<T> {
    device: Arc<Device>,
    buffer: ManuallyDrop<Box<[u8]>>,
    overlapped: ManuallyDrop<Overlapped>,
    pending: bool,
    _marker: PhantomData<T>
}

impl<T> Debug for IoBuffer<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IoBuffer")
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

impl<T> IoBuffer<T> {
    pub fn new(device: Arc<Device>, size: usize) -> HidResult<Self> {
        let overlapped = Overlapped::new()?;
        let buffer = vec![0; size].into_boxed_slice();
        Ok(IoBuffer {
            device,
            buffer: ManuallyDrop::new(buffer),
            overlapped: ManuallyDrop::new(overlapped),
            pending: false,
            _marker: PhantomData
        })
    }

    async fn wait_for_write_to_complete(&mut self) -> HidResult<()> {
        if self.pending {
            loop {
                match self.get_result()? {
                    Some(size) => {
                        trace!("Completed write operation (transferred {} bytes)", size);
                        self.pending = false;
                        return Ok(());
                    }
                    None => self.overlapped.wait_for_completion().await?
                }
            }
        }
        Ok(())
    }

    fn start_io<F>(&mut self, operation: F) -> HidResult<()>
    where
        F: FnOnce(&Device, &mut [u8], &mut Overlapped) -> windows::core::Result<()>
    {
        assert!(!self.pending, "I/O operation already pending");
        self.overlapped.reset_event()?;
        let result = operation(&self.device, &mut self.buffer, &mut self.overlapped);
        match result {
            Ok(_) => {
                self.pending = true;
            }
            Err(err) if err.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => {
                self.pending = true;
            }
            // An error other than ERROR_IO_PENDING leaves no outstanding request.
            Err(err) => return Err(err.into())
        }
        Ok(())
    }

    fn cancel_io(&mut self) -> HidResult<()> {
        match unsafe { CancelIoEx(self.device.handle(), Some(self.overlapped.as_raw())) } {
            Ok(()) => Ok(()),
            Err(err) if err.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => Ok(()),
            Err(err) => Err(err.into())
        }
    }

    fn get_result(&mut self) -> HidResult<Option<usize>> {
        let mut bytes_transferred = 0;
        let result = unsafe { GetOverlappedResult(self.device.handle(), self.overlapped.as_raw(), &mut bytes_transferred, false) };
        match result {
            Ok(()) => Ok(Some(bytes_transferred as usize)),
            Err(err) if err.code() == HRESULT::from_win32(ERROR_IO_INCOMPLETE.0) => Ok(None),
            Err(err) => Err(err.into())
        }
    }
}

impl<T> Drop for IoBuffer<T> {
    fn drop(&mut self) {
        if self.pending && !self.get_result().is_ok_and(|result| result.is_some()) {
            if let Err(err) = self.cancel_io() {
                warn!("Could not request cancellation of HID I/O: {err}");
            }
            // CancelIoEx only requests cancellation, including on a disconnected
            // device. The event belongs to this OVERLAPPED and signals completion.
            match self.overlapped.completion_signaled(CANCEL_WAIT_MS) {
                Ok(true) => {}
                result => {
                    // A driver can fail to complete the request. Keep the kernel's
                    // pointers valid without holding up reconnection indefinitely.
                    error!("HID I/O completion unconfirmed, retaining its allocations: {result:?}");
                    return;
                }
            }
        }
        // SAFETY: No request is outstanding, its result was retrieved, or Windows
        // signaled the request's completion event. Windows no longer uses either pointer.
        unsafe {
            ManuallyDrop::drop(&mut self.buffer);
            ManuallyDrop::drop(&mut self.overlapped);
        }
    }
}

impl IoBuffer<Readable> {
    fn start_read(&mut self) -> HidResult<()> {
        self.start_io(|device, buffer, overlapped| unsafe {
            trace!("Starting new read operation");
            ReadFile(device.handle(), Some(buffer), None, Some(overlapped.as_raw_mut()))
        })
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> HidResult<usize> {
        loop {
            match self.pending {
                false => self.start_read()?,
                true => match self.get_result()? {
                    Some(size) => {
                        trace!("Completed read operation (retrieved {} bytes)", size);
                        let mut data = &self.buffer[..size];
                        if data[0] == 0x0 {
                            data = &data[1..];
                        }
                        let mut copy_len = data.len();
                        if copy_len > buf.len() {
                            debug!(
                                "Input report ({}) is larger than the provided buffer ({}), truncating data",
                                copy_len,
                                buf.len()
                            );
                            copy_len = buf.len();
                        }
                        buf[..copy_len].copy_from_slice(&data[..copy_len]);
                        self.pending = false;
                        return Ok(copy_len);
                    }
                    None => self.overlapped.wait_for_completion().await?
                }
            }
        }
    }
}

impl IoBuffer<Writable> {
    fn start_write(&mut self) -> HidResult<()> {
        self.start_io(|device, buffer, overlapped| unsafe {
            trace!("Starting new write operation");
            WriteFile(device.handle(), Some(buffer), None, Some(overlapped.as_raw_mut()))
        })
    }

    pub async fn write(&mut self, data: &[u8]) -> HidResult<()> {
        self.wait_for_write_to_complete()
            .await
            .unwrap_or_else(|err| error!("Abandoned write failed: {err}"));

        trace!("Filling write buffer with data");
        let mut data_size = data.len();
        if data_size > self.buffer.len() {
            debug!(
                "Data size ({}) exceeds maximum buffer size ({}), truncating data",
                data_size,
                self.buffer.len()
            );
            data_size = self.buffer.len();
        }
        self.buffer[data_size..].fill(0);
        self.buffer[..data_size].copy_from_slice(&data[..data_size]);

        self.start_write()?;
        self.wait_for_write_to_complete().await?;
        Ok(())
    }
}

const IOCTL_HID_GET_FEATURE: u32 = 0x000B0192;
const IOCTL_HID_SET_FEATURE: u32 = 0x000B0191;

impl IoBuffer<Feature> {
    fn start_feature_read(&mut self, report_id: u8) -> HidResult<()> {
        self.buffer[0] = report_id;
        self.start_io(|device, buffer, overlapped| unsafe {
            trace!("Starting feature read for report ID {}", report_id);
            DeviceIoControl(
                device.handle(),
                IOCTL_HID_GET_FEATURE,
                None,
                0,
                Some(buffer.as_mut_ptr() as *mut std::ffi::c_void),
                buffer.len() as u32,
                None,
                Some(overlapped.as_raw_mut())
            )
        })
    }

    fn start_feature_write(&mut self) -> HidResult<()> {
        self.start_io(|device, buffer, overlapped| unsafe {
            trace!("Starting feature write operation");
            DeviceIoControl(
                device.handle(),
                IOCTL_HID_SET_FEATURE,
                Some(buffer.as_ptr() as *const std::ffi::c_void),
                buffer.len() as u32,
                None,
                0,
                None,
                Some(overlapped.as_raw_mut())
            )
        })
    }

    pub async fn read_feature_report(&mut self, buf: &mut [u8]) -> HidResult<usize> {
        let report_id = buf[0];

        loop {
            match self.pending {
                false => self.start_feature_read(report_id)?,
                true => match self.get_result()? {
                    Some(size) => {
                        trace!("Completed feature read operation (retrieved {} bytes)", size);
                        let data = &self.buffer[..size];
                        let copy_len = std::cmp::min(data.len(), buf.len());
                        buf[..copy_len].copy_from_slice(&data[..copy_len]);
                        self.pending = false;
                        return Ok(copy_len);
                    }
                    None => self.overlapped.wait_for_completion().await?
                }
            }
        }
    }

    pub async fn write_feature_report(&mut self, buf: &[u8]) -> HidResult<()> {
        self.wait_for_write_to_complete()
            .await
            .unwrap_or_else(|err| error!("Abandoned feature write failed: {err}"));

        trace!("Filling feature write buffer with data");
        let mut data_size = buf.len();
        if data_size > self.buffer.len() {
            debug!(
                "Data size ({}) exceeds maximum buffer size ({}), truncating data",
                data_size,
                self.buffer.len()
            );
            data_size = self.buffer.len();
        }
        self.buffer[data_size..].fill(0);
        self.buffer[..data_size].copy_from_slice(&buf[..data_size]);

        self.start_feature_write()?;
        self.wait_for_write_to_complete().await?;
        Ok(())
    }
}

struct Overlapped {
    inner: *mut OVERLAPPED,
    event: HANDLE,
    waiter: HandleWaiter
}

impl Overlapped {
    pub fn new() -> HidResult<Self> {
        // SAFETY: Windows creates a private manual-reset event. Async waiters must
        // leave it signaled so teardown can also observe I/O completion.
        let event = unsafe { CreateEventW(None, true, false, None)? };
        Ok(Overlapped {
            inner: Box::into_raw(Box::new(OVERLAPPED {
                hEvent: event,
                ..Default::default()
            })),
            event,
            waiter: HandleWaiter::new(event)
        })
    }

    fn reset_event(&self) -> HidResult<()> {
        // SAFETY: The event is open and the previous operation has completed.
        unsafe { ResetEvent(self.event)? };
        Ok(())
    }

    fn completion_signaled(&self, timeout_ms: u32) -> HidResult<bool> {
        // SAFETY: The event is owned by self and remains open throughout the wait.
        match unsafe { WaitForSingleObject(self.event, timeout_ms) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(windows::core::Error::from_win32().into())
        }
    }

    pub async fn wait_for_completion(&mut self) -> HidResult<()> {
        self.waiter.wait().await
    }

    pub fn as_raw(&self) -> *const OVERLAPPED {
        self.inner
    }

    pub fn as_raw_mut(&mut self) -> *mut OVERLAPPED {
        self.inner
    }
}

unsafe impl Send for Overlapped {}
unsafe impl Sync for Overlapped {}

impl Drop for Overlapped {
    fn drop(&mut self) {
        let inner = unsafe { Box::from_raw(self.inner) };
        unsafe { CloseHandle(inner.hEvent).unwrap_or_else(|err| warn!("Failed to close handle: {err}")) };
    }
}

#[cfg(test)]
mod tests {
    use super::Overlapped;
    use windows::Win32::System::Threading::SetEvent;

    #[test]
    fn completion_stays_signaled_for_teardown_after_a_wait() {
        let request = Overlapped::new().unwrap();
        assert!(!request.completion_signaled(0).unwrap());

        // SAFETY: This test owns an open event with no pending I/O.
        unsafe { SetEvent(request.event).unwrap() };
        assert!(request.completion_signaled(0).unwrap());
        assert!(request.completion_signaled(0).unwrap());

        request.reset_event().unwrap();
        assert!(!request.completion_signaled(0).unwrap());
    }
}
