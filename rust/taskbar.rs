use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::HWND,
    System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    },
    UI::Shell::{ITaskbarList3, TBPF_NOPROGRESS, TBPF_NORMAL, TaskbarList},
};

pub struct Taskbar {
    interface: Option<ITaskbarList3>,
    progress: Option<u64>,
    initialized: bool,
}

impl Taskbar {
    pub fn new() -> Self {
        // Windows shell COM calls stay on the native UI thread.
        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
        let interface = unsafe {
            CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                .and_then(|interface| {
                    interface.HrInit()?;
                    Ok(interface)
                })
                .ok()
        };
        Self {
            interface,
            progress: None,
            initialized,
        }
    }

    pub fn set(&mut self, frame: &eframe::Frame, average: Option<f32>) {
        let progress = average.map(|fraction| (fraction.clamp(0.0, 1.0) * 1000.0) as u64);
        if progress == self.progress {
            return;
        }
        let Some(interface) = &self.interface else {
            return;
        };
        let Ok(handle) = frame.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return;
        };
        let window = HWND(handle.hwnd.get() as *mut _);
        let result = unsafe {
            match progress {
                Some(progress) => interface
                    .SetProgressState(window, TBPF_NORMAL)
                    .and_then(|_| interface.SetProgressValue(window, progress, 1000)),
                None => interface.SetProgressState(window, TBPF_NOPROGRESS),
            }
        };
        if result.is_ok() {
            self.progress = progress;
        }
    }
}

impl Drop for Taskbar {
    fn drop(&mut self) {
        self.interface.take();
        if self.initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}
