//! Native-endian SPA PODs. Sizes exclude the eight-byte POD header and
//! individual property values are padded to the next eight-byte boundary.
use crate::pipewire_dl::SpaPod;
use anyhow::{Context, Result, ensure};

pub const SPA_PARAM_ENUM_FORMAT: u32 = 3;
pub const SPA_PARAM_FORMAT: u32 = 4;
pub const SPA_PARAM_BUFFERS: u32 = 5;
pub const SPA_DATA_MEM_PTR: u32 = 1;
pub const SPA_DATA_MEM_FD: u32 = 2;
pub const SPA_DATA_DMA_BUF: u32 = 3;
const ID: u32 = 3;
const INT: u32 = 4;
const LONG: u32 = 5;
const RECT: u32 = 10;
const FRACTION: u32 = 11;
const OBJECT: u32 = 15;
const CHOICE: u32 = 19;
const FORMAT: u32 = 0x40003;
const BUFFERS: u32 = 0x40004;
const AUDIO_FORMAT: u32 = 0x10001;
const RATE: u32 = 0x10003;
const CHANNELS: u32 = 0x10004;
const S16_LE: u32 = 0x103;
const VIDEO_FORMAT: u32 = 0x20001;
const MODIFIER: u32 = 0x20002;
const SIZE: u32 = 0x20003;
const FRAMERATE: u32 = 0x20004;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum SpaVideoFormat {
    BGRx = 8,
    BGRA = 12,
    RGBx = 7,
    RGBA = 11,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoFormatInfo {
    pub format: SpaVideoFormat,
    pub width: u32,
    pub height: u32,
    pub modifier: Option<u64>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormatInfo {
    pub sample_rate: u32,
    pub channels: u32,
}

#[repr(C, align(8))]
struct Pair(u32, u32);
pub struct PodBuilder(Vec<Pair>);
impl PodBuilder {
    fn object(kind: u32, id: u32) -> Self {
        Self(vec![Pair(8, OBJECT), Pair(kind, id)])
    }
    fn property(&mut self, key: u32, flags: u32, kind: u32, words: &[u32]) {
        self.0.push(Pair(key, flags));
        self.0.push(Pair(words.len() as u32 * 4, kind));
        self.0.extend(
            words
                .chunks(2)
                .map(|p| Pair(p[0], p.get(1).copied().unwrap_or(0))),
        );
        self.0[0].0 = (self.0.len() as u32 - 1) * 8;
    }
    fn scalar(&mut self, key: u32, kind: u32, value: u32) {
        self.property(key, 0, kind, &[value]);
    }
    fn format(media: u32) -> Self {
        let mut pod = Self::object(FORMAT, SPA_PARAM_ENUM_FORMAT);
        pod.scalar(1, ID, media);
        pod.scalar(2, ID, 1);
        pod
    }
    pub fn audio_format(sample_rate: u32) -> Self {
        let mut pod = Self::format(1);
        pod.scalar(AUDIO_FORMAT, ID, S16_LE);
        pod.scalar(RATE, INT, sample_rate);
        pod.scalar(CHANNELS, INT, 1);
        pod
    }
    pub fn video_format(modifier: Option<u64>) -> Self {
        let mut pod = Self::format(2);
        // Choice: kind, flags, child size/type, default, alternatives.
        pod.property(VIDEO_FORMAT, 0, CHOICE, &[3, 0, 4, ID, 8, 8, 12, 7, 11]);
        if let Some(value) = modifier {
            let bytes = value.to_ne_bytes();
            pod.property(MODIFIER, 8, LONG, &[word(&bytes), word(&bytes[4..])]);
        }
        pod.property(
            SIZE,
            0,
            CHOICE,
            &[1, 0, 8, RECT, 1920, 1080, 1, 1, 8192, 8192],
        );
        pod.property(
            FRAMERATE,
            0,
            CHOICE,
            &[1, 0, 8, FRACTION, 30, 1, 0, 1, 60, 1],
        );
        pod
    }
    pub fn buffers(count: u32, size: u32, stride: u32, align: u32) -> Self {
        let mut pod = Self::object(BUFFERS, SPA_PARAM_BUFFERS);
        for (key, value) in [(1, count), (2, 1), (3, size), (4, stride), (5, align)] {
            pod.scalar(key, INT, value);
        }
        let mask = (1 << SPA_DATA_MEM_PTR) | (1 << SPA_DATA_MEM_FD) | (1 << SPA_DATA_DMA_BUF);
        pod.property(6, 0, CHOICE, &[4, 0, 4, INT, mask]);
        pod
    }
    pub fn as_ptr(&self) -> *const SpaPod {
        self.0.as_ptr().cast()
    }
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: Pair is two initialized u32s with no inter-field or tail padding.
        unsafe { std::slice::from_raw_parts(self.as_ptr().cast(), self.0.len() * 8) }
    }
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_ne_bytes(bytes[..4].try_into().unwrap())
}

pub struct PodReader<'a> {
    props: &'a [u8],
}
impl<'a> PodReader<'a> {
    /// # Safety
    /// The pointer must reference a readable POD, including its declared body,
    /// throughout 'a. A stream parameter is borrowed only during param_changed.
    pub unsafe fn from_ptr(ptr: *const SpaPod) -> Result<Self> {
        ensure!(!ptr.is_null(), "null parameter");
        let size = unsafe { (*ptr).size } as usize;
        ensure!(size <= isize::MAX as usize - 8, "oversized POD");
        Self::new(unsafe { std::slice::from_raw_parts(ptr.cast(), size + 8) })
    }
    pub fn new(bytes: &'a [u8]) -> Result<Self> {
        ensure!(
            bytes.len() >= 16
                && word(&bytes[4..]) == OBJECT
                && word(&bytes[8..]) == FORMAT
                && matches!(word(&bytes[12..]), SPA_PARAM_ENUM_FORMAT | SPA_PARAM_FORMAT),
            "expected SPA format object"
        );
        let len = word(bytes) as usize;
        ensure!(len >= 8 && len <= bytes.len() - 8, "invalid object size");
        Ok(Self {
            props: &bytes[16..8 + len],
        })
    }
    fn get(&self, key: u32, kind: u32, size: usize) -> Result<Option<&'a [u8]>> {
        let mut rest = self.props;
        let mut found = None;
        while !rest.is_empty() {
            ensure!(rest.len() >= 16, "truncated property");
            let n = word(&rest[8..]) as usize;
            ensure!(n <= rest.len() - 16, "truncated value");
            let padded = n.next_multiple_of(8);
            ensure!(padded <= rest.len() - 16, "truncated padding");
            if word(rest) == key {
                ensure!(found.is_none(), "duplicate format key");
                let body = &rest[16..16 + n];
                let ty = word(&rest[12..]);
                found = Some(if ty == CHOICE {
                    ensure!(
                        n >= 16 + size
                            && word(&body[8..]) as usize == size
                            && word(&body[12..]) == kind
                            && (n - 16).is_multiple_of(size),
                        "invalid choice"
                    );
                    &body[16..16 + size]
                } else {
                    ensure!(ty == kind && n == size, "wrong format property type");
                    body
                });
            }
            rest = &rest[16 + padded..];
        }
        Ok(found)
    }
    fn number(&self, key: u32, kind: u32) -> Result<u32> {
        Ok(word(
            self.get(key, kind, 4)?.context("missing format field")?,
        ))
    }
    pub fn audio_format(&self) -> Result<AudioFormatInfo> {
        ensure!(
            self.number(1, ID)? == 1
                && self.number(2, ID)? == 1
                && self.number(AUDIO_FORMAT, ID)? == S16_LE,
            "expected raw S16_LE audio"
        );
        let sample_rate = self.number(RATE, INT)?;
        let channels = self.number(CHANNELS, INT)?;
        ensure!(
            (1..=i32::MAX as u32).contains(&sample_rate) && (1..=64).contains(&channels),
            "invalid audio format"
        );
        Ok(AudioFormatInfo {
            sample_rate,
            channels,
        })
    }
    pub fn video_format(&self) -> Result<VideoFormatInfo> {
        ensure!(
            self.number(1, ID)? == 2 && self.number(2, ID)? == 1,
            "expected raw video"
        );
        let format = match self.number(VIDEO_FORMAT, ID)? {
            8 => SpaVideoFormat::BGRx,
            12 => SpaVideoFormat::BGRA,
            7 => SpaVideoFormat::RGBx,
            11 => SpaVideoFormat::RGBA,
            _ => anyhow::bail!("unsupported pixel format"),
        };
        let size = self
            .get(SIZE, RECT, 8)?
            .context("missing video dimensions")?;
        let (width, height) = (word(size), word(&size[4..]));
        ensure!(width > 0 && height > 0, "invalid dimensions");
        let modifier = self
            .get(MODIFIER, LONG, 8)?
            .map(|b| u64::from_ne_bytes(b.try_into().unwrap()));
        Ok(VideoFormatInfo {
            format,
            width,
            height,
            modifier,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(pod: &PodBuilder) -> Vec<u32> {
        assert_eq!(pod.as_ptr() as usize % 8, 0);
        assert_eq!(pod.as_bytes().len() % 8, 0);
        pod.as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| word(v))
            .collect()
    }
    #[test]
    fn audio_bytes_and_negotiated_format() {
        for rate in [16000, 24000] {
            let pod = PodBuilder::audio_format(rate);
            assert_eq!(
                words(&pod),
                [
                    128, 15, 262147, 3, 1, 0, 4, 3, 1, 0, 2, 0, 4, 3, 1, 0, 65537, 0, 4, 3, 259, 0,
                    65539, 0, 4, 4, rate, 0, 65540, 0, 4, 4, 1, 0
                ]
            );
            let mut data = pod.as_bytes().to_vec();
            data[12..16].copy_from_slice(&4u32.to_ne_bytes());
            assert_eq!(
                PodReader::new(&data).unwrap().audio_format().unwrap(),
                AudioFormatInfo {
                    sample_rate: rate,
                    channels: 1
                }
            );
            for len in 0..data.len() {
                assert!(PodReader::new(&data[..len]).is_err());
            }
        }
    }
    #[test]
    fn video_choices_and_fixed_values() {
        for modifier in [None, Some(0), Some(0xdeadbeef12345678)] {
            let pod = PodBuilder::video_format(modifier);
            let w = words(&pod);
            assert_eq!(
                &w[16..30],
                &[131073, 0, 36, 19, 3, 0, 4, 3, 8, 8, 12, 7, 11, 0]
            );
            assert_eq!(
                &w[w.len() - 28..],
                &[
                    131075, 0, 40, 19, 1, 0, 8, 10, 1920, 1080, 1, 1, 8192, 8192, 131076, 0, 40,
                    19, 1, 0, 8, 11, 30, 1, 0, 1, 60, 1
                ]
            );
            let info = unsafe { PodReader::from_ptr(pod.as_ptr()) }
                .unwrap()
                .video_format()
                .unwrap();
            assert_eq!(
                info,
                VideoFormatInfo {
                    format: SpaVideoFormat::BGRx,
                    width: 1920,
                    height: 1080,
                    modifier
                }
            );
        }
        for format in [
            SpaVideoFormat::BGRx,
            SpaVideoFormat::BGRA,
            SpaVideoFormat::RGBx,
            SpaVideoFormat::RGBA,
        ] {
            let mut pod = PodBuilder::format(2);
            pod.0[1].1 = SPA_PARAM_FORMAT;
            pod.scalar(VIDEO_FORMAT, ID, format as u32);
            pod.property(SIZE, 0, RECT, &[1280, 720]);
            let info = PodReader::new(pod.as_bytes())
                .unwrap()
                .video_format()
                .unwrap();
            assert_eq!((info.format, info.width, info.height), (format, 1280, 720));
        }
    }
    #[test]
    fn buffers_and_malformed_properties() {
        let w = words(&PodBuilder::buffers(4, 4096, 128, 16));
        assert_eq!(&w[..10], &[168, 15, 262148, 5, 1, 0, 4, 4, 4, 0]);
        assert_eq!(&w[34..], &[6, 0, 20, 19, 4, 0, 4, 4, 14, 0]);
        let mut p = PodBuilder::audio_format(16000);
        p.0[3].0 = u32::MAX;
        assert!(
            PodReader::new(p.as_bytes())
                .unwrap()
                .audio_format()
                .is_err()
        );
        let mut p = PodBuilder::video_format(None);
        p.0[11].0 = 0;
        assert!(
            PodReader::new(p.as_bytes())
                .unwrap()
                .video_format()
                .is_err()
        );
    }
}
