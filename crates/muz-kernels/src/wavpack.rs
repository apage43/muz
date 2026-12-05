use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
};

// Private float framing version, distinct from WavPack's compressed block version.
const MAGIC: &[u8; 8] = b"wvpkMZF1";
const BLOCK: usize = 4096;
const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &byte| {
        CRC_TABLE[((crc as u8) ^ byte) as usize] ^ (crc >> 8)
    })
}
pub fn write_wavpack_stereo(
    path: &Path,
    sample_rate: u32,
    left: &[f32],
    right: &[f32],
) -> io::Result<()> {
    let mut w = WavpackWriter::create(path, sample_rate)?;
    w.write(left, right)?;
    w.finish()
}

/// A stereo file in the framing [`write_wavpack_stereo`] writes, written as the
/// audio arrives: full blocks go to disk as soon as they fill, and
/// [`Self::finish`] writes the last block and the frame count into the header.
/// A writer dropped without finishing leaves a file that does not read back.
pub struct WavpackWriter {
    file: BufWriter<File>,
    sample_rate: u32,
    frames: u64,
    /// Interleaved little-endian samples of the block being filled.
    block: Vec<u8>,
}

impl WavpackWriter {
    pub fn create(path: &Path, sample_rate: u32) -> io::Result<Self> {
        if sample_rate == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut file = BufWriter::new(File::create(path)?);
        file.write_all(MAGIC)?;
        // The header is written again with the frame count on finishing.
        file.write_all(&[0; 16])?;
        Ok(Self {
            file,
            sample_rate,
            frames: 0,
            block: Vec::with_capacity(BLOCK * 8),
        })
    }

    /// Frames written so far.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Appends `left` and `right`, which must be of equal length.
    pub fn write(&mut self, left: &[f32], right: &[f32]) -> io::Result<()> {
        if left.len() != right.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for (&a, &b) in left.iter().zip(right) {
            self.block.extend(a.to_le_bytes());
            self.block.extend(b.to_le_bytes());
            if self.block.len() == BLOCK * 8 {
                self.flush_block()?;
            }
        }
        self.frames += left.len() as u64;
        Ok(())
    }

    fn flush_block(&mut self) -> io::Result<()> {
        if !self.block.is_empty() {
            self.file.write_all(&crc32(&self.block).to_le_bytes())?;
            self.file.write_all(&self.block)?;
            self.block.clear();
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.flush_block()?;
        let mut header = [0; 12];
        header[..4].copy_from_slice(&self.sample_rate.to_le_bytes());
        header[4..].copy_from_slice(&self.frames.to_le_bytes());
        self.file.seek(SeekFrom::Start(MAGIC.len() as u64))?;
        self.file.write_all(&header)?;
        self.file.write_all(&crc32(&header).to_le_bytes())?;
        self.file.flush()
    }
}
pub fn read_wavpack_stereo(path: &Path) -> io::Result<(u32, Vec<f32>, Vec<f32>)> {
    let mut r = BufReader::new(File::open(path)?);
    let mut magic = [0; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        if &magic[..4] != b"wvpk" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // The reference decoder validates compressed WavPack block checksums.
        let output = std::process::Command::new("wvunpack")
            .args(["-q", "-w"])
            .arg(path.canonicalize()?)
            .args(["-o", "-"])
            .output()?;
        if !output.status.success() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        return crate::samples::wav(std::io::Cursor::new(output.stdout));
    }
    let mut header = [0; 12];
    let mut sum = [0; 4];
    r.read_exact(&mut header)?;
    r.read_exact(&mut sum)?;
    let rate = u32::from_le_bytes(header[..4].try_into().unwrap());
    let mut count = u64::from_le_bytes(header[4..].try_into().unwrap());
    if rate == 0 || crc32(&header) != u32::from_le_bytes(sum) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let (mut l, mut right) = (Vec::new(), Vec::new());
    let mut buf = vec![0; BLOCK * 8];
    while count > 0 {
        let n = count.min(BLOCK as u64);
        let bytes = &mut buf[..n as usize * 8];
        r.read_exact(&mut sum)?;
        r.read_exact(bytes)?;
        if crc32(bytes) != u32::from_le_bytes(sum) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for pair in bytes.as_chunks::<8>().0 {
            l.push(f32::from_le_bytes(pair[..4].try_into().unwrap()));
            right.push(f32::from_le_bytes(pair[4..].try_into().unwrap()));
        }
        count -= n;
    }
    if r.read(&mut sum)? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((rate, l, right))
}
