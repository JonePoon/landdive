//! Convert the linear scRGB desktop to the SDR range used by the video encoder.
use half::f16;

/// Indexing by the raw FP16 bits keeps powers and float conversions out of the
/// pixel loop. Clip extended highlights at the display's configured SDR white.
pub(super) struct SdrLookup(Box<[u8; 65536]>);

impl SdrLookup {
    pub(super) fn new(white: f32) -> Self {
        let mut table = Box::new([0; 65536]);
        for bits in 0..=u16::MAX {
            let linear = (f16::from_bits(bits).to_f32() / white).clamp(0.0, 1.0);
            let srgb = if linear <= 0.0031308 {
                12.92 * linear
            } else {
                1.055 * linear.powf(1.0 / 2.4) - 0.055
            };
            table[usize::from(bits)] = (srgb * 255.0).round() as u8;
        }
        Self(table)
    }

    pub(super) fn convert_row(&self, rgba: &[u8], bgra: &mut [u8]) {
        let channel = |lo, hi| self.0[usize::from(u16::from_le_bytes([lo, hi]))];
        for (src, dst) in rgba
            .as_chunks::<8>()
            .0
            .iter()
            .zip(bgra.as_chunks_mut::<4>().0)
        {
            *dst = [
                channel(src[4], src[5]),
                channel(src[2], src[3]),
                channel(src[0], src[1]),
                255,
            ];
        }
    }
}

/// Match DXGI's GDI device name to the active display path. Windows reports
/// SDR white in thousandths of scRGB's nominal 80 nit white.
#[cfg(windows)]
pub(super) fn sdr_white(device_name: &[u16; 32]) -> Option<f32> {
    use windows_sys::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
        QueryDisplayConfig,
    };

    let (mut n_paths, mut n_modes) = (0, 0);
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut n_paths, &mut n_modes) }
        != 0
    {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut n_paths,
            paths.as_mut_ptr(),
            &mut n_modes,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    } != 0
    {
        return None;
    }
    for path in paths.into_iter().take(n_paths as usize) {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0
            || source.viewGdiDeviceName.split(|c| *c == 0).next()
                != device_name.split(|c| *c == 0).next()
        {
            continue;
        }
        let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } == 0 && white.SDRWhiteLevel > 0
        {
            return Some(white.SDRWhiteLevel as f32 / 1000.0);
        }
    }
    None
}
