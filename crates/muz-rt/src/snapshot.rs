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
    ($ty:ty, $read:ident, $write:ident, $read_all:ident, $write_all:ident) => {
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
        impl SnapshotReader<'_> {
            /// Reads `values.len()` values in one bounds check: the same bytes as that many
            /// calls of the single-value read.
            pub fn $read_all(&mut self, values: &mut [$ty]) -> Result<(), SnapshotError> {
                const SIZE: usize = core::mem::size_of::<$ty>();
                let bytes = self.read_bytes(values.len().saturating_mul(SIZE))?;
                for (value, chunk) in values.iter_mut().zip(bytes.as_chunks::<SIZE>().0) {
                    *value = <$ty>::from_le_bytes(*chunk);
                }
                Ok(())
            }
        }
        impl SnapshotWriter<'_> {
            pub fn $write(&mut self, value: $ty) -> Result<(), SnapshotError> {
                self.write_bytes(&value.to_le_bytes())
            }
            /// Writes `values` in one bounds check: the same bytes as one single-value write
            /// per value.
            pub fn $write_all(&mut self, values: &[$ty]) -> Result<(), SnapshotError> {
                const SIZE: usize = core::mem::size_of::<$ty>();
                let end = self.pos.saturating_add(values.len().saturating_mul(SIZE));
                let dst = self
                    .dst
                    .get_mut(self.pos..end)
                    .ok_or(SnapshotError::BufferTooSmall {
                        required_bytes: end,
                    })?;
                for (chunk, value) in dst.as_chunks_mut::<SIZE>().0.iter_mut().zip(values) {
                    *chunk = value.to_le_bytes();
                }
                self.pos = end;
                Ok(())
            }
        }
    };
}
scalar!(u32, read_u32, write_u32, read_u32s, write_u32s);
scalar!(u64, read_u64, write_u64, read_u64s, write_u64s);
scalar!(f32, read_f32, write_f32, read_f32s, write_f32s);
scalar!(f64, read_f64, write_f64, read_f64s, write_f64s);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slice_writes_match_single_writes() {
        let values = [1.5_f32, -0.25, f32::MAX, 0.];
        let (mut one, mut all) = ([0; 17], [0; 17]);
        let mut w = SnapshotWriter::new(&mut one);
        for v in values {
            w.write_f32(v).unwrap();
        }
        let mut w = SnapshotWriter::new(&mut all);
        w.write_f32s(&values).unwrap();
        assert_eq!(w.position(), 16);
        assert_eq!(
            w.write_f32s(&values[..1]),
            Err(SnapshotError::BufferTooSmall { required_bytes: 20 })
        );
        assert_eq!(one, all);
        let mut back = [0.; 4];
        SnapshotReader::new(&all).read_f32s(&mut back).unwrap();
        assert_eq!(back, values);
    }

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
        assert!(r.read_f32s(&mut [0.; 1]).is_err());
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
}
