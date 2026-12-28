//! Pure Rust DirectShow source filter backing `virtualcam` managed cameras.
//!
//! One DLL serves every registered DirectShow camera: the requested CLSID is
//! the camera id, validated against the camera records written by the
//! manager. The filter exposes one capture output pin and advertises the
//! current format (the live producer's, else the registered idle default,
//! else the user's last one) plus every other registered pixel format at the
//! same size and rate. One graph at a time may connect; it publishes its
//! negotiated format so the producer can switch pixel format. Frames are
//! pushed as the producer publishes them from its transport v2 ring — black
//! while no producer (or one in another format) is attached.
//!
//! Loader-lock discipline: there is no `DllMain` work at all; everything is
//! initialized lazily through normal COM activation. Every exported function
//! and COM method runs inside `guard`, so a Rust panic becomes
//! `E_UNEXPECTED` instead of unwinding into the host process.

#![cfg(windows)]
#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(linker_messages)]

mod config;
mod consumer;
mod factory;
mod filter;
mod media_type;
mod pin;
mod stream;
mod transport;
mod win;

use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind};

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_POINTER, E_UNEXPECTED, S_FALSE, S_OK};
use windows::Win32::System::Com::IClassFactory;
use windows_core::{GUID, HRESULT, Interface};

/// Live COM objects, server locks, and worker threads; non-zero keeps the DLL loaded.
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// RAII contribution to [`LIVE`].
pub(crate) struct ModuleRef(());

impl ModuleRef {
    pub(crate) fn new() -> Self {
        LIVE.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for ModuleRef {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs `f`, converting a panic into `E_UNEXPECTED`.
pub(crate) fn guard<T>(f: impl FnOnce() -> windows_core::Result<T>) -> windows_core::Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(E_UNEXPECTED.into()))
}

/// [`guard`] for methods that return a raw `HRESULT`.
pub(crate) fn guard_hr(f: impl FnOnce() -> HRESULT) -> HRESULT {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(E_UNEXPECTED)
}

/// COM entry point: returns the class factory of a registered camera.
///
/// # Safety
///
/// Called by COM with valid `rclsid`/`riid` pointers and a writable `ppv`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(rclsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    guard_hr(|| {
        if ppv.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM passes a writable out pointer.
        unsafe { *ppv = core::ptr::null_mut() };
        if rclsid.is_null() || riid.is_null() {
            return E_POINTER;
        }
        // SAFETY: Non-null pointers supplied by COM.
        let (clsid, iid) = unsafe { (*rclsid, *riid) };
        let Some(camera) = config::CameraConfig::load(virtualcam_protocol::CameraId::from_u128(clsid.to_u128())) else {
            return CLASS_E_CLASSNOTAVAILABLE;
        };
        let factory: IClassFactory = factory::ClassFactory::new(camera).into();
        // SAFETY: Standard QueryInterface into the caller's out pointer.
        unsafe { factory.query(&iid, ppv) }
    })
}

/// COM entry point: reports whether no object, lock, or worker is alive.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE.load(Ordering::SeqCst) == 0 { S_OK } else { S_FALSE }
}

#[cfg(test)]
mod tests {
    use virtualcam_protocol::registry::{BACKEND_DIRECTSHOW, CAMERAS_KEY, values};
    use virtualcam_protocol::{ColorSpace, FrameRate, PixelFormat, VideoFormat};
    use windows::Win32::Media::DirectShow::{IAMStreamConfig, IBaseFilter, IPin, State_Paused, VFW_S_CANT_CUE, VIDEO_STREAM_CONFIG_CAPS};
    use windows::Win32::Media::KernelStreaming::IKsPropertySet;
    use windows::Win32::Media::MediaFoundation::AM_MEDIA_TYPE;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
    use windows_core::PCWSTR;

    use super::*;
    use crate::media_type::{Header, MediaType, parse};
    use crate::win::wide;

    struct Record(String);

    impl Drop for Record {
        fn drop(&mut self) {
            let path = wide(&self.0);
            // SAFETY: Removes only this test's HKCU record.
            let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr())) };
        }
    }

    fn write_record(id: virtualcam_protocol::CameraId, format: VideoFormat) -> Record {
        use windows::Win32::System::Registry::{HKEY, KEY_WRITE, REG_BINARY, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW};
        let path = format!(r"{CAMERAS_KEY}\{id}");
        let wide_path = wide(&path);
        let mut key = HKEY::default();
        // SAFETY: Test-only HKCU key creation with valid out pointer.
        unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, PCWSTR(wide_path.as_ptr()), None, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None) }
            .ok()
            .expect("create record");
        let set = |name: &str, kind, data: &[u8]| {
            let name = wide(name);
            // SAFETY: Open key, valid buffers.
            unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, kind, Some(data)) }.ok().expect("set value");
        };
        set(values::BACKEND, REG_DWORD, &BACKEND_DIRECTSHOW.to_le_bytes());
        let name: Vec<u8> = wide("Unit Test Cam").iter().flat_map(|u| u.to_le_bytes()).collect();
        set(values::NAME, REG_SZ, &name);
        set(values::FORMAT, REG_BINARY, &format.to_wire().expect("wire").to_bytes());
        let formats = virtualcam_protocol::registry::encode_pixel_formats(&[PixelFormat::Nv12, PixelFormat::Uyvy, PixelFormat::Rgb24]);
        set(values::PIXEL_FORMATS, REG_BINARY, &formats);
        let rates = virtualcam_protocol::registry::encode_frame_rates(&[FrameRate::fps(25), FrameRate::fps(60)]);
        set(values::FRAME_RATES, REG_BINARY, &rates);
        // SAFETY: Closes the key opened above.
        let _ = unsafe { RegCloseKey(key) };
        Record(path)
    }

    static COM_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn filter_exposes_capture_pin_caps_and_live_source_state() {
        let _com_guard = COM_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Test thread joins the MTA.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let id = virtualcam_protocol::CameraId::from_u128(0x7E57_0000_0000_4000_8000_0000_0000_0000 | u128::from(std::process::id()));
        let format = VideoFormat::new(PixelFormat::Uyvy, 352, 288, FrameRate::fps(25)).with_color(ColorSpace::BT709_FULL);
        let _record = write_record(id, format);
        let clsid = GUID::from_u128(id.to_u128());

        {
            let mut factory: *mut c_void = core::ptr::null_mut();
            // SAFETY: Valid pointers for the export.
            assert_eq!(unsafe { DllGetClassObject(&clsid, &IClassFactory::IID, &mut factory) }, S_OK);
            // SAFETY: The export returned one owned IClassFactory reference.
            let factory = unsafe { IClassFactory::from_raw(factory) };
            // SAFETY: Valid factory.
            let filter: IBaseFilter = unsafe { factory.CreateInstance(None) }.expect("create filter");
            // SAFETY: Valid filter; the pin name is NUL-terminated.
            let pin: IPin = unsafe { filter.FindPin(windows_core::w!("Capture")) }.expect("capture pin");
            assert_eq!(unsafe { filter.GetClassID() }.expect("clsid"), clsid);

            let ks: IKsPropertySet = pin.cast().expect("IKsPropertySet");
            let mut category = GUID::zeroed();
            let mut returned = 0_u32;
            let set = GUID::from_u128(virtualcam_protocol::dshow::guids::AMPROPSETID_PIN);
            // SAFETY: Valid buffers for one GUID.
            unsafe { ks.Get(&set, 0, core::ptr::null(), 0, (&raw mut category).cast(), 16, &mut returned) }.expect("pin category");
            assert_eq!(category, GUID::from_u128(virtualcam_protocol::dshow::guids::PIN_CATEGORY_CAPTURE));

            // Idle advertises the registered default; GetStreamCaps must not deadlock.
            let config: IAMStreamConfig = pin.cast().expect("IAMStreamConfig");
            let mut count = 0;
            let mut size = 0;
            // SAFETY: Valid out pointers.
            unsafe { config.GetNumberOfCapabilities(&mut count, &mut size) }.expect("caps count");
            // UYVY (current), NV12 and RGB24 at 25 (current) and 60 FPS (25 is not repeated),
            // each paired with VIDEOINFOHEADER2 first and VIDEOINFOHEADER as fallback.
            assert_eq!((count, size as usize), (12, size_of::<VIDEO_STREAM_CONFIG_CAPS>()));
            let mut caps = VIDEO_STREAM_CONFIG_CAPS::default();
            // Each pixel format is offered at every registered rate, current rate first.
            for (pair_index, expected, interval, expected_color) in [
                (0, PixelFormat::Uyvy, 400_000, Some(ColorSpace::BT709_FULL)),
                (1, PixelFormat::Uyvy, 166_666, Some(ColorSpace::BT709_FULL)),
                (2, PixelFormat::Nv12, 400_000, Some(ColorSpace::BT709_FULL)),
                (3, PixelFormat::Nv12, 166_666, Some(ColorSpace::BT709_FULL)),
                (4, PixelFormat::Rgb24, 400_000, Some(ColorSpace::SRGB)),
                (5, PixelFormat::Rgb24, 166_666, Some(ColorSpace::SRGB)),
            ] {
                for (offset, expected_header, expected_type_color, expected_guid) in [
                    (0_i32, Header::VideoInfo2, expected_color, GUID::from_u128(virtualcam_protocol::dshow::guids::FORMAT_VIDEO_INFO2)),
                    (1_i32, Header::VideoInfo, None, GUID::from_u128(virtualcam_protocol::dshow::guids::FORMAT_VIDEO_INFO)),
                ] {
                    let index = pair_index * 2 + offset;
                    let mut mt: *mut AM_MEDIA_TYPE = core::ptr::null_mut();
                    // SAFETY: Valid out pointers; `caps` has the reported size.
                    unsafe { config.GetStreamCaps(index, &mut mt, (&raw mut caps).cast()) }.expect("stream caps");
                    // SAFETY: `mt` is a valid heap media type we now own.
                    let parsed = unsafe { parse(mt) }.expect("parse caps type");
                    assert_eq!((parsed.pixel_format, parsed.width, parsed.height, parsed.interval_100ns), (expected, 352, 288, interval));
                    assert_eq!((parsed.header, parsed.color, caps.guid), (expected_header, expected_type_color, expected_guid));
                    assert_eq!((caps.MinFrameInterval, caps.MaxFrameInterval), (interval, interval));
                    // SAFETY: Frees the caller-owned type (format block, then struct).
                    unsafe {
                        drop(MediaType(core::ptr::read(mt)));
                        CoTaskMemFree(Some(mt.cast()));
                    }
                }
            }

            // EnumMediaTypes offers VIDEOINFOHEADER2 first and VIDEOINFOHEADER as fallback.
            // SAFETY: Valid pin.
            let enum_mt = unsafe { pin.EnumMediaTypes() }.expect("enum media types");
            let mut batch: [*mut AM_MEDIA_TYPE; 2] = [core::ptr::null_mut(); 2];
            let mut fetched = 0_u32;
            // SAFETY: Valid array of two out pointers.
            unsafe { enum_mt.Next(&mut batch, Some(&mut fetched)) }.ok().expect("next two media types");
            assert_eq!(fetched, 2);
            // SAFETY: Both returned pointers are owned AM_MEDIA_TYPE allocations.
            let (first, second) = unsafe { (parse(batch[0]).expect("first"), parse(batch[1]).expect("second")) };
            assert_eq!((first.header, first.color), (Header::VideoInfo2, Some(ColorSpace::BT709_FULL)));
            assert_eq!((second.header, second.color), (Header::VideoInfo, None));
            for ptr in batch {
                // SAFETY: Frees caller-owned types.
                unsafe {
                    drop(MediaType(core::ptr::read(ptr)));
                    CoTaskMemFree(Some(ptr.cast()));
                }
            }

            // A live source reports VFW_S_CANT_CUE while paused.
            // SAFETY: Valid filter.
            unsafe { filter.Pause() }.expect("pause");
            let mut state = Default::default();
            // SAFETY: Raw vtable call to observe the success code.
            let hr = unsafe { (Interface::vtable(&filter).base__.GetState)(filter.as_raw(), 0, &mut state) };
            assert_eq!((hr, state), (VFW_S_CANT_CUE, State_Paused));
            // SAFETY: Valid filter.
            unsafe { filter.Stop() }.expect("stop");
            assert_eq!(DllCanUnloadNow(), S_FALSE);
        }
        assert_eq!(DllCanUnloadNow(), S_OK, "every object released");

        let mut unknown: *mut c_void = core::ptr::null_mut();
        let missing = GUID::from_u128(0x7E57_FFFF_0000_4000_8000_0000_0000_0001);
        // SAFETY: Valid pointers for the export.
        assert_eq!(unsafe { DllGetClassObject(&missing, &IClassFactory::IID, &mut unknown) }, CLASS_E_CLASSNOTAVAILABLE);
        assert!(unknown.is_null());
    }

    #[windows_core::implement(windows::Win32::Media::DirectShow::IPin, windows::Win32::Media::DirectShow::IMemInputPin)]
    #[derive(Default)]
    struct MockReceiver {
        received: std::sync::Arc<AtomicUsize>,
        refuse: std::sync::Arc<core::sync::atomic::AtomicBool>,
        refused: std::sync::Arc<AtomicUsize>,
    }

    impl windows::Win32::Media::DirectShow::IPin_Impl for MockReceiver_Impl {
        fn Connect(&self, _preceivepin: windows_core::Ref<IPin>, _pmt: *const AM_MEDIA_TYPE) -> windows_core::Result<()> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn ReceiveConnection(&self, _pconnector: windows_core::Ref<IPin>, _pmt: *const AM_MEDIA_TYPE) -> windows_core::Result<()> {
            Ok(())
        }
        fn Disconnect(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn ConnectedTo(&self) -> windows_core::Result<IPin> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn ConnectionMediaType(&self, _pmt: *mut AM_MEDIA_TYPE) -> windows_core::Result<()> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn QueryPinInfo(&self, _pinfo: *mut windows::Win32::Media::DirectShow::PIN_INFO) -> windows_core::Result<()> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn QueryDirection(&self) -> windows_core::Result<windows::Win32::Media::DirectShow::PIN_DIRECTION> {
            Ok(windows::Win32::Media::DirectShow::PINDIR_INPUT)
        }
        fn QueryId(&self) -> windows_core::Result<windows_core::PWSTR> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn QueryAccept(&self, _pmt: *const AM_MEDIA_TYPE) -> HRESULT {
            S_OK
        }
        fn EnumMediaTypes(&self) -> windows_core::Result<windows::Win32::Media::DirectShow::IEnumMediaTypes> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn QueryInternalConnections(&self, _ap_pin: windows_core::OutRef<IPin>, _n_pin: *mut u32) -> windows_core::Result<()> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn EndOfStream(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn BeginFlush(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn EndFlush(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn NewSegment(&self, _tstart: i64, _tstop: i64, _drate: f64) -> windows_core::Result<()> {
            Ok(())
        }
    }

    impl windows::Win32::Media::DirectShow::IMemInputPin_Impl for MockReceiver_Impl {
        fn GetAllocator(&self) -> windows_core::Result<windows::Win32::Media::DirectShow::IMemAllocator> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn NotifyAllocator(&self, _pallocator: windows_core::Ref<windows::Win32::Media::DirectShow::IMemAllocator>, _breadonly: windows_core::BOOL) -> windows_core::Result<()> {
            Ok(())
        }
        fn GetAllocatorRequirements(&self) -> windows_core::Result<windows::Win32::Media::DirectShow::ALLOCATOR_PROPERTIES> {
            Err(windows::Win32::Foundation::E_NOTIMPL.into())
        }
        fn Receive(&self, _psample: windows_core::Ref<windows::Win32::Media::DirectShow::IMediaSample>) -> windows_core::Result<()> {
            if self.refuse.load(Ordering::SeqCst) {
                self.refused.fetch_add(1, Ordering::SeqCst);
                return Err(S_FALSE.into());
            }
            self.received.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn ReceiveMultiple(&self, _psamples: *const Option<windows::Win32::Media::DirectShow::IMediaSample>, _nsamples: i32) -> windows_core::Result<i32> {
            Ok(0)
        }
        fn ReceiveCanBlock(&self) -> windows_core::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn connect_publishes_color_signaled_and_enforces_connected_color() {
        use virtualcam_protocol::dshow::{DshowNames, DshowRequest, REQUEST_STATE_CONNECTED, REQUEST_STATE_NONE, guids};
        use windows::Win32::Media::DirectShow::VFW_E_ALREADY_CONNECTED;

        let _com_guard = COM_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Test thread joins the MTA.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let id = virtualcam_protocol::CameraId::from_u128(0x7E57_0001_0000_4000_8000_0000_0000_0000 | u128::from(std::process::id()));
        let default = VideoFormat::new(PixelFormat::Nv12, 1280, 720, FrameRate::fps(30)).with_color(ColorSpace::BT709);
        let _record = write_record(id, default);
        let clsid = GUID::from_u128(id.to_u128());

        let mut factory: *mut c_void = core::ptr::null_mut();
        // SAFETY: Valid pointers for the export.
        assert_eq!(unsafe { DllGetClassObject(&clsid, &IClassFactory::IID, &mut factory) }, S_OK);
        // SAFETY: The export returned one owned IClassFactory reference.
        let factory = unsafe { IClassFactory::from_raw(factory) };
        // SAFETY: Valid factory.
        let filter: IBaseFilter = unsafe { factory.CreateInstance(None) }.expect("create filter");
        // SAFETY: Valid filter; pin name is NUL-terminated.
        let pin: IPin = unsafe { filter.FindPin(windows_core::w!("Capture")) }.expect("capture pin");
        let config: IAMStreamConfig = pin.cast().expect("IAMStreamConfig");
        let receiver: IPin = MockReceiver::default().into();
        let request_name = DshowNames::for_camera(id).request;
        let read_request = || {
            let view = crate::win::ReadView::open(&request_name).expect("request view");
            // SAFETY: Live, aligned request mapping.
            unsafe { DshowRequest::snapshot(view.as_ptr().cast()) }.expect("request snapshot")
        };

        // 1. Connecting with VIDEOINFOHEADER2 publishes color_signaled = true and rejects conflicting color updates.
        let bt601 = VideoFormat::new(PixelFormat::Nv12, 1280, 720, FrameRate::fps(30)).with_color(ColorSpace::BT601);
        let vih2_bt601 = MediaType::new(&bt601, Header::VideoInfo2).expect("build vih2");
        // SAFETY: Valid peer pin and owned media type.
        unsafe { pin.Connect(&receiver, Some(&vih2_bt601.0)) }.expect("connect vih2");
        // Keep the section open like a live producer so Drop's REQUEST_STATE_NONE remains observable after Disconnect.
        let _held_request = crate::win::ReadView::open(&request_name).expect("hold request view");
        let snapshot = read_request();
        assert_eq!(snapshot.state, REQUEST_STATE_CONNECTED);
        assert!(snapshot.color_signaled());
        assert_eq!(snapshot.format.decode().expect("decode"), bt601);

        let mut count = 0;
        let mut size = 0;
        // SAFETY: Valid out pointers.
        unsafe { config.GetNumberOfCapabilities(&mut count, &mut size) }.expect("connected caps count");
        assert_eq!(count, 1);
        let mut caps_mt: *mut AM_MEDIA_TYPE = core::ptr::null_mut();
        let mut caps = VIDEO_STREAM_CONFIG_CAPS::default();
        // SAFETY: Valid out pointers.
        unsafe { config.GetStreamCaps(0, &mut caps_mt, (&raw mut caps).cast()) }.expect("connected stream caps");
        assert_eq!(caps.guid, GUID::from_u128(guids::FORMAT_VIDEO_INFO2));
        // SAFETY: `caps_mt` is owned.
        unsafe {
            assert_eq!(parse(caps_mt).expect("parse connected").header, Header::VideoInfo2);
            drop(MediaType(core::ptr::read(caps_mt)));
            CoTaskMemFree(Some(caps_mt.cast()));
        }

        let vih2_bt709 = MediaType::new(&default, Header::VideoInfo2).expect("build bt709");
        // SAFETY: Valid media type.
        assert_eq!(unsafe { pin.QueryAccept(&vih2_bt709.0) }, S_FALSE);
        // SAFETY: Valid media type.
        assert_eq!(unsafe { config.SetFormat(&vih2_bt709.0) }.map_err(|e| e.code()), Err(VFW_E_ALREADY_CONNECTED));
        // SAFETY: Valid connected pin.
        unsafe { pin.Disconnect() }.expect("disconnect vih2");
        let snapshot = read_request();
        assert_eq!((snapshot.state, snapshot.flags), (REQUEST_STATE_NONE, 0));

        // 2. Connecting with VIDEOINFOHEADER clears color_signaled and keeps GetStreamCaps on VIDEOINFOHEADER.
        let vih1 = MediaType::new(&default, Header::VideoInfo).expect("build vih1");
        // SAFETY: Valid peer pin and owned media type.
        unsafe { pin.Connect(&receiver, Some(&vih1.0)) }.expect("connect vih1");
        let snapshot = read_request();
        assert_eq!(snapshot.state, REQUEST_STATE_CONNECTED);
        assert!(!snapshot.color_signaled());
        let mut caps_mt: *mut AM_MEDIA_TYPE = core::ptr::null_mut();
        // SAFETY: Valid out pointers.
        unsafe { config.GetStreamCaps(0, &mut caps_mt, (&raw mut caps).cast()) }.expect("connected vih1 caps");
        assert_eq!(caps.guid, GUID::from_u128(guids::FORMAT_VIDEO_INFO));
        // SAFETY: `caps_mt` is owned.
        unsafe {
            assert_eq!(parse(caps_mt).expect("parse vih1").header, Header::VideoInfo);
            drop(MediaType(core::ptr::read(caps_mt)));
            CoTaskMemFree(Some(caps_mt.cast()));
        }
        // SAFETY: Valid connected pin.
        unsafe { pin.Disconnect() }.expect("disconnect vih1");

        // 3. Unconnected SetFormat preserves explicit colorimetry in GetFormat until SetFormat(null).
        // SAFETY: Valid media type.
        unsafe { config.SetFormat(&vih2_bt601.0) }.expect("set preferred format");
        // SAFETY: Valid GetFormat call.
        let preferred_mt = unsafe { config.GetFormat() }.expect("get preferred format");
        // SAFETY: `preferred_mt` is owned.
        let parsed_preferred = unsafe {
            let parsed = parse(preferred_mt).expect("parse preferred");
            drop(MediaType(core::ptr::read(preferred_mt)));
            CoTaskMemFree(Some(preferred_mt.cast()));
            parsed
        };
        assert_eq!((parsed_preferred.header, parsed_preferred.color), (Header::VideoInfo2, Some(ColorSpace::BT601)));
        // SAFETY: Null clears the preferred format.
        unsafe { config.SetFormat(core::ptr::null()) }.expect("clear preferred");
    }

    #[test]
    fn unconnected_negotiation_checks_offered_pixel_format_size_and_rate() {
        use windows::Win32::Media::DirectShow::{VFW_E_ALREADY_CONNECTED, VFW_E_INVALIDMEDIATYPE, VFW_E_NO_ACCEPTABLE_TYPES};
        use windows::Win32::Media::MediaFoundation::VIDEOINFOHEADER;

        let _com_guard = COM_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Test thread joins the MTA.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let id = virtualcam_protocol::CameraId::from_u128(0x7E57_0002_0000_4000_8000_0000_0000_0000 | u128::from(std::process::id()));
        let default = VideoFormat::new(PixelFormat::Nv12, 1280, 720, FrameRate::fps(30));
        let _record = write_record(id, default);
        let clsid = GUID::from_u128(id.to_u128());

        let mut factory: *mut c_void = core::ptr::null_mut();
        // SAFETY: Valid pointers for the export.
        assert_eq!(unsafe { DllGetClassObject(&clsid, &IClassFactory::IID, &mut factory) }, S_OK);
        // SAFETY: The export returned one owned IClassFactory reference.
        let factory = unsafe { IClassFactory::from_raw(factory) };
        // SAFETY: Valid factory.
        let filter: IBaseFilter = unsafe { factory.CreateInstance(None) }.expect("create filter");
        // SAFETY: Valid filter; pin name is NUL-terminated.
        let pin: IPin = unsafe { filter.FindPin(windows_core::w!("Capture")) }.expect("capture pin");
        let config: IAMStreamConfig = pin.cast().expect("IAMStreamConfig");
        let receiver: IPin = MockReceiver::default().into();

        // Record offers NV12, UYVY, RGB24 at 1280x720 @ 30, 25, 60 FPS.
        let unoffered_cases = [
            VideoFormat::new(PixelFormat::Bgra32, 1280, 720, FrameRate::fps(30)),
            VideoFormat::new(PixelFormat::Nv12, 640, 480, FrameRate::fps(30)),
            VideoFormat::new(PixelFormat::Nv12, 1280, 720, FrameRate::fps(15)),
        ];
        for format in unoffered_cases {
            let mt = MediaType::new(&format, Header::VideoInfo2).expect("build");
            // SAFETY: Valid owned media type and peer pin.
            unsafe {
                assert_eq!(pin.QueryAccept(&mt.0), S_FALSE, "QueryAccept must reject {format}");
                assert_eq!(config.SetFormat(&mt.0).map_err(|e| e.code()), Err(VFW_E_INVALIDMEDIATYPE), "SetFormat must reject {format}");
                assert_eq!(pin.Connect(&receiver, Some(&mt.0)).map_err(|e| e.code()), Err(VFW_E_NO_ACCEPTABLE_TYPES), "Connect must reject {format}");
            }
        }

        // Offered pixel format and rate are accepted, and switching directly back
        // to the underlying default rate (30 FPS, not repeated in frame_rates) works
        // without needing SetFormat(null) first.
        let offered_alt = MediaType::new(&VideoFormat::new(PixelFormat::Uyvy, 1280, 720, FrameRate::fps(60)), Header::VideoInfo2).expect("build");
        let default_mt = MediaType::new(&default, Header::VideoInfo2).expect("build");
        // SAFETY: Valid owned media types.
        unsafe {
            assert_eq!(pin.QueryAccept(&offered_alt.0), S_OK);
            config.SetFormat(&offered_alt.0).expect("accept offered format and rate");
            assert_eq!(pin.QueryAccept(&default_mt.0), S_OK);
            config.SetFormat(&default_mt.0).expect("switch back to underlying default format and rate");
            config.SetFormat(core::ptr::null()).expect("clear preferred");
        }

        // Unspecified AvgTimePerFrame (0) matches the offered pixel format and size;
        // once connected, SetFormat with a differing size or rate reports VFW_E_ALREADY_CONNECTED.
        let mut unspecified_rate = MediaType::new(&default, Header::VideoInfo).expect("build");
        // SAFETY: Owned VIDEOINFOHEADER block.
        unsafe { (*unspecified_rate.0.pbFormat.cast::<VIDEOINFOHEADER>()).AvgTimePerFrame = 0 };
        let other_size = MediaType::new(&VideoFormat::new(PixelFormat::Nv12, 640, 480, FrameRate::fps(30)), Header::VideoInfo2).expect("build");
        // SAFETY: Valid owned media types and peer pin.
        unsafe {
            assert_eq!(pin.QueryAccept(&unspecified_rate.0), S_OK);
            pin.Connect(&receiver, Some(&unspecified_rate.0)).expect("connect with unspecified interval");
            assert_eq!(config.SetFormat(&other_size.0).map_err(|e| e.code()), Err(VFW_E_ALREADY_CONNECTED));
            pin.Disconnect().expect("disconnect");
        }
    }

    #[test]
    fn receive_refusal_stops_current_run_and_resumes_after_pause_and_run() {
        use core::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let _com_guard = COM_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Test thread joins the MTA.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let id = virtualcam_protocol::CameraId::from_u128(0x7E57_0003_0000_4000_8000_0000_0000_0000 | u128::from(std::process::id()));
        let default = VideoFormat::new(PixelFormat::Nv12, 64, 48, FrameRate::fps(60));
        let _record = write_record(id, default);
        let clsid = GUID::from_u128(id.to_u128());

        let mut factory: *mut c_void = core::ptr::null_mut();
        // SAFETY: Valid pointers for the export.
        assert_eq!(unsafe { DllGetClassObject(&clsid, &IClassFactory::IID, &mut factory) }, S_OK);
        // SAFETY: The export returned one owned IClassFactory reference.
        let factory = unsafe { IClassFactory::from_raw(factory) };
        // SAFETY: Valid factory.
        let filter: IBaseFilter = unsafe { factory.CreateInstance(None) }.expect("create filter");
        // SAFETY: Valid filter; pin name is NUL-terminated.
        let pin: IPin = unsafe { filter.FindPin(windows_core::w!("Capture")) }.expect("capture pin");

        let received = Arc::new(AtomicUsize::new(0));
        let refuse = Arc::new(AtomicBool::new(false));
        let refused = Arc::new(AtomicUsize::new(0));
        let receiver: IPin = MockReceiver {
            received: Arc::clone(&received),
            refuse: Arc::clone(&refuse),
            refused: Arc::clone(&refused),
        }
        .into();
        let mt = MediaType::new(&default, Header::VideoInfo2).expect("build");

        let wait_counter = |counter: &AtomicUsize, target: usize, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while counter.load(Ordering::SeqCst) < target {
                assert!(Instant::now() < deadline, "timed out waiting for {target} {label} (got {})", counter.load(Ordering::SeqCst));
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        // SAFETY: Valid filter, pin, and owned media type.
        unsafe {
            pin.Connect(&receiver, Some(&mt.0)).expect("connect");
            filter.Run(0).expect("run");
        }
        wait_counter(&received, 2, "samples");

        // Downstream returns S_FALSE: delivery stops after that single refusal
        // and stays latched for the remainder of this run.
        refuse.store(true, Ordering::SeqCst);
        wait_counter(&refused, 1, "refusal");
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(refused.load(Ordering::SeqCst), 1, "worker must not keep calling Receive after S_FALSE");
        refuse.store(false, Ordering::SeqCst);
        let stopped_at = received.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(received.load(Ordering::SeqCst), stopped_at, "refusal must stay latched for the current run");

        // Pause -> Run starts a new run epoch and resumes delivery without requiring Stop.
        // SAFETY: Valid filter.
        unsafe {
            filter.Pause().expect("pause");
            filter.Run(0).expect("resume");
        }
        wait_counter(&received, stopped_at + 2, "resumed samples");

        // SAFETY: Valid filter and pin.
        unsafe {
            filter.Stop().expect("stop");
            pin.Disconnect().expect("disconnect");
        }
    }
}
