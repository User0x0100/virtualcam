#[cfg(any(feature = "directshow", feature = "media-foundation"))]
use virtualcam::AppId;
use virtualcam::{
    CameraType, ColorSpace, ConsumerNegotiation, Error, FormatError, FrameRate, ObsOptions, PixelFormat, UnityCaptureFormat, UnityCaptureMirrorMode, UnityCaptureOptions, UnityCaptureResizeMode, VideoFormat, VirtualCamera,
};

#[test]
fn pixel_format_validates_dimensions_and_checked_sizes() {
    assert_eq!(PixelFormat::Nv12.frame_size(1920, 1080), Ok(3_110_400));
    assert_eq!(PixelFormat::Rgba8.frame_size(1920, 1080), Ok(8_294_400));

    for format in [PixelFormat::Nv12, PixelFormat::Rgba8, PixelFormat::Rgba16FloatGamma, PixelFormat::Rgba16FloatLinear] {
        assert_eq!(format.frame_size(0, 2), Err(FormatError::InvalidDimensions));
        assert_eq!(format.frame_size(2, 0), Err(FormatError::InvalidDimensions));
    }
    assert_eq!(PixelFormat::Nv12.frame_size(3, 2), Err(FormatError::InvalidDimensions));
    assert_eq!(PixelFormat::Nv12.frame_size(2, 3), Err(FormatError::InvalidDimensions));
    assert_eq!(PixelFormat::Rgba8.frame_size(u32::MAX, u32::MAX), Err(FormatError::FrameSizeOverflow));
    assert_eq!(PixelFormat::Rgba16FloatLinear.frame_size(2, 3), Ok(48));
    assert_eq!(Error::from(FormatError::InvalidDimensions), Error::InvalidDimensions);
}

#[test]
fn managed_formats_cover_common_yuv_and_rgb_encodings() {
    for format in PixelFormat::MANAGED {
        let video = VideoFormat::new(format, 1280, 720, FrameRate::fps(60));
        assert!(video.validate().is_ok(), "{format:?}");
    }
    let hdr = VideoFormat::new(PixelFormat::P010, 3840, 2160, FrameRate { numerator: 60_000, denominator: 1001 }).with_color(ColorSpace::BT2100_PQ);
    assert_eq!(hdr.validate().map(|v| v.frame_size()), Ok(3840 * 2160 * 3));
    let negotiation = ConsumerNegotiation { format: hdr, color_signaled: true };
    let copied = negotiation;
    assert_eq!(copied, negotiation);
    assert!(copied.color_signaled);
    assert_eq!(copied.format.color, ColorSpace::BT2100_PQ);
    assert_eq!(VideoFormat::new(PixelFormat::Rgba8, 2, 2, FrameRate::fps(30)).validate().map(|_| ()), Err(FormatError::UnsupportedPixelFormat));
    #[cfg(any(feature = "directshow", feature = "media-foundation"))]
    {
        assert_eq!(AppId::new("com.example.app").map(|id| id.to_string()), Ok("com.example.app".into()));
        assert_eq!("bad id".parse::<AppId>(), Err(Error::InvalidAppId));
    }
}

#[test]
fn backend_options_are_independent_and_match_upstream_defaults() {
    assert_eq!(ObsOptions::default().frame_rate, FrameRate { numerator: 30, denominator: 1 });
    assert!(!ObsOptions::default().force_open);

    let unity = UnityCaptureOptions::default();
    assert_eq!(unity.capture_number, 0);
    assert_eq!(unity.format, UnityCaptureFormat::Rgba8);
    assert_eq!(unity.format.bytes_per_pixel(), 4);
    assert_eq!(unity.stride_pixels, None);
    assert_eq!(unity.resize_mode, UnityCaptureResizeMode::Disabled);
    assert_eq!(unity.mirror_mode, UnityCaptureMirrorMode::Disabled);
    assert_eq!(unity.timeout_ms, 1000);
}

#[test]
fn cameras_can_move_to_a_dedicated_producer_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<VirtualCamera>();
    #[cfg(any(feature = "directshow", feature = "media-foundation"))]
    assert_send::<virtualcam::ManagedCameraManager>();
}

#[test]
fn errors_preserve_useful_display_context() {
    assert_eq!(Error::FrameSizeMismatch { expected: 12, actual: 9 }.to_string(), "frame size mismatch: expected 12 bytes, got 9");
    assert_eq!(Error::Windows { operation: "MapViewOfFile", code: 5 }.to_string(), "Win32 operation MapViewOfFile failed with code 5");
}

#[cfg(windows)]
#[test]
fn open_rejects_invalid_configuration_before_driver_discovery() {
    let zero_width = ObsOptions {
        width: 0,
        height: 2,
        ..ObsOptions::default()
    };
    assert!(matches!(VirtualCamera::open_obs(zero_width), Err(Error::InvalidDimensions)));

    let invalid_rate = ObsOptions {
        width: 2,
        height: 2,
        frame_rate: FrameRate { numerator: 0, denominator: 1 },
        force_open: false,
    };
    assert!(matches!(VirtualCamera::open_obs(invalid_rate), Err(Error::InvalidFrameRate)));

    assert!(matches!(
        VirtualCamera::open_unity_capture(UnityCaptureOptions {
            capture_number: UnityCaptureOptions::MAX_CAPTURE_NUMBER + 1,
            ..UnityCaptureOptions::default()
        }),
        Err(Error::Protocol { backend: CameraType::UnityCapture, .. })
    ));
}

#[cfg(not(windows))]
#[test]
fn open_reports_unsupported_platform() {
    assert!(matches!(VirtualCamera::open_obs(ObsOptions::default()), Err(Error::UnsupportedPlatform)));
    assert!(matches!(VirtualCamera::open_unity_capture(UnityCaptureOptions::default()), Err(Error::UnsupportedPlatform)));
}

#[cfg(feature = "cuda")]
#[test]
fn cuda_stream_round_trips_opaque_raw_handle() {
    use core::ffi::c_void;

    use virtualcam::CudaStream;

    let raw = 0x1234_usize as *mut c_void;
    // SAFETY: The opaque sentinel is never submitted to CUDA in this API test.
    let stream = unsafe { CudaStream::from_raw(raw) };
    assert_eq!(stream.as_raw(), raw);
}

#[cfg(feature = "directshow")]
#[test]
fn directshow_public_types_are_available_independently() {
    use virtualcam::{DirectShowRegistration, ManagedBackend, ManagedCameraManager, ManagedCameraRegistration, RegistrationScope};

    let reg = DirectShowRegistration::new("DS Cam");
    assert_eq!(reg.scope, RegistrationScope::CurrentUser);
    assert_eq!(ManagedBackend::DirectShow, ManagedBackend::DirectShow);
    assert_eq!(CameraType::ManagedDirectShow, CameraType::ManagedDirectShow);
    let wrapped: ManagedCameraRegistration = reg.into();
    assert!(matches!(wrapped, ManagedCameraRegistration::DirectShow(_)));
    let _manager = ManagedCameraManager::new().with_dshow_source("virtualcam_dshow.dll");
}

#[cfg(feature = "media-foundation")]
#[test]
fn media_foundation_public_types_are_available_independently() {
    use virtualcam::{ManagedBackend, ManagedCameraRegistration, MediaFoundationRegistration};

    let default = VideoFormat::new(PixelFormat::Nv12, 1280, 720, FrameRate::fps(30));
    let reg = MediaFoundationRegistration::single("MF Cam", default);
    assert_eq!(ManagedBackend::MediaFoundation, ManagedBackend::MediaFoundation);
    assert_eq!(CameraType::ManagedMediaFoundation, CameraType::ManagedMediaFoundation);
    let wrapped: ManagedCameraRegistration = reg.into();
    assert!(matches!(wrapped, ManagedCameraRegistration::MediaFoundation(_)));
}
