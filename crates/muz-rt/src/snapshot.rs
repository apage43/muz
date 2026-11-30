use super::SnapshotError;

pub struct SnapshotWriter<'a> {
    dst: &'a mut [u8],
    pos: usize,
}
pub struct SnapshotReader<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> SnapshotWriter<'a> {
    pub fn new(dst: &'a mut [u8]) -> Self {
        Self { dst, pos: 0 }
    }
    pub fn position(&self) -> usize {
        self.pos
    }
    pub fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        let end = self.pos.saturating_add(bytes.len());
        self.dst
            .get_mut(self.pos..end)
            .ok_or(SnapshotError::BufferTooSmall {
                required_bytes: end,
            })?
            .copy_from_slice(bytes);
        self.pos = end;
        Ok(())
    }
    pub fn write_header(
        &mut self,
        magic: u32,
        version: u16,
        sample_rate: u32,
    ) -> Result<(), SnapshotError> {
        self.write_u32(magic)?;
        self.write_bytes(&version.to_le_bytes())?;
        self.write_u32(sample_rate)
    }
}
impl<'a> SnapshotReader<'a> {
    pub fn new(src: &'a [u8]) -> Self {
        Self { src, pos: 0 }
    }
    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self.pos.saturating_add(len);
        let bytes = self
            .src
            .get(self.pos..end)
            .ok_or(SnapshotError::BufferTooSmall {
                required_bytes: end,
            })?;
        self.pos = end;
        Ok(bytes)
    }
    pub fn read_header(
        &mut self,
        expected_magic: u32,
        expected_version: u16,
        expected_sample_rate: u32,
    ) -> Result<(), SnapshotError> {
        if self.read_u32()? != expected_magic
            || self.read_bytes(2)? != expected_version.to_le_bytes()
        {
            return Err(SnapshotError::InvalidMagicOrVersion);
        }
        let found = self.read_u32()?;
        if found != expected_sample_rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: expected_sample_rate,
                found,
            });
        }
        Ok(())
    }
}
macro_rules! scalar {
    ($ty:ty, $read:ident, $write:ident) => {
        impl SnapshotReader<'_> {
            pub fn $read(&mut self) -> Result<$ty, SnapshotError> {
                let bytes = self.read_bytes(core::mem::size_of::<$ty>())?;
                Ok(<$ty>::from_le_bytes(
                    bytes
                        .try_into()
                        .map_err(|_| SnapshotError::CorruptPayload)?,
                ))
            }
        }
        impl SnapshotWriter<'_> {
            pub fn $write(&mut self, value: $ty) -> Result<(), SnapshotError> {
                self.write_bytes(&value.to_le_bytes())
            }
        }
    };
}
scalar!(u32, read_u32, write_u32);
scalar!(u64, read_u64, write_u64);
scalar!(f32, read_f32, write_f32);
scalar!(f64, read_f64, write_f64);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioBlock, FadeMask, apply_strip_crossfade};
    #[test]
    fn binary_roundtrip_and_header_errors() {
        let mut buf = [0; 35];
        let mut w = SnapshotWriter::new(&mut buf);
        w.write_header(3, 1, 48000).unwrap();
        w.write_f32(-1.0).unwrap();
        w.write_u64(u64::MAX).unwrap();
        w.write_f64(0.25).unwrap();
        w.write_bytes(&[1; 5]).unwrap();
        assert_eq!(
            w.write_u32(0),
            Err(SnapshotError::BufferTooSmall { required_bytes: 39 })
        );
        let mut r = SnapshotReader::new(&buf);
        r.read_header(3, 1, 48000).unwrap();
        assert_eq!(r.read_f32(), Ok(-1.0));
        assert_eq!(r.read_u64(), Ok(u64::MAX));
        assert_eq!(r.read_f64(), Ok(0.25));
        assert_eq!(r.read_bytes(5), Ok(&[1; 5][..]));
        assert!(r.read_f32().is_err());
        assert_eq!(
            SnapshotReader::new(&buf).read_header(3, 2, 48000),
            Err(SnapshotError::InvalidMagicOrVersion)
        );
        assert_eq!(
            SnapshotReader::new(&buf).read_header(3, 1, 44100),
            Err(SnapshotError::SampleRateMismatch {
                expected: 44100,
                found: 48000
            })
        );
    }
    #[test]
    fn masked_strip_ramps() {
        let mut mask = FadeMask::<2>::new();
        mask.set(65);
        for (strip, up, expected) in [
            (65, true, [0., 0.5, 1.]),
            (65, false, [1., 0.5, 0.]),
            (64, false, [1.; 3]),
        ] {
            let mut samples = [1.; 3];
            apply_strip_crossfade(
                &mut AudioBlock {
                    inputs: &[],
                    sidechain: &[],
                    outputs: &mut [&mut samples],
                    frames: 3,
                    sample_rate: 48000,
                },
                strip,
                &mask,
                up,
            );
            assert_eq!(samples, expected);
        }
    }
}
