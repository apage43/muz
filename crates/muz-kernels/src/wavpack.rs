use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Write},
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
    if left.len() != right.len() || sample_rate == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut w = BufWriter::new(File::create(path)?);
    w.write_all(MAGIC)?;
    let mut header = [0; 12];
    header[..4].copy_from_slice(&sample_rate.to_le_bytes());
    header[4..].copy_from_slice(&(left.len() as u64).to_le_bytes());
    w.write_all(&header)?;
    w.write_all(&crc32(&header).to_le_bytes())?;
    let mut buf = Vec::with_capacity(BLOCK * 8);
    for (l, r) in left.chunks(BLOCK).zip(right.chunks(BLOCK)) {
        buf.clear();
        for (&a, &b) in l.iter().zip(r) {
            buf.extend(a.to_le_bytes());
            buf.extend(b.to_le_bytes());
        }
        w.write_all(&crc32(&buf).to_le_bytes())?;
        w.write_all(&buf)?;
    }
    w.flush()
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
        for pair in bytes.chunks_exact(8) {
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
