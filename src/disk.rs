//! Positional file access and safe file names.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

pub struct DiskFile(File);

impl DiskFile {
    /// Open or create a file of exactly `size` bytes without allocating it.
    pub fn open(path: &Path, size: u64) -> io::Result<Self> {
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        if f.metadata()?.len() != size {
            // Must come before the size is set: NTFS otherwise zero-fills the
            // whole gap on the first write near the end of the file.
            #[cfg(windows)]
            mark_sparse(&f)?;
            f.set_len(size)?;
        }
        Ok(DiskFile(f))
    }

    #[cfg(unix)]
    pub fn write_at(&self, buf: &[u8], at: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(&self.0, buf, at)
    }
    #[cfg(unix)]
    pub fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.0, buf, at)
    }

    #[cfg(windows)]
    pub fn write_at(&self, mut buf: &[u8], mut at: u64) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = self.0.seek_write(buf, at)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            buf = &buf[n..];
            at += n as u64;
        }
        Ok(())
    }
    #[cfg(windows)]
    pub fn read_at(&self, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = self.0.seek_read(buf, at)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[n..];
            at += n as u64;
        }
        Ok(())
    }

    pub fn sync(&self) -> io::Result<()> {
        self.0.sync_data()
    }

    pub fn hash(&self, start: u64, end: u64) -> io::Result<[u8; 32]> {
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0u8; (1 << 20).min((end - start) as usize)];
        let mut at = start;
        while at < end {
            let n = buf.len().min((end - at) as usize);
            self.read_at(&mut buf[..n], at)?;
            h.update(&buf[..n]);
            at += n as u64;
        }
        Ok(*h.finalize().as_bytes())
    }
}

#[cfg(windows)]
fn mark_sparse(f: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE};
    let mut got = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    // exFAT and FAT32 have no sparse files. The download still works there.
    if ok == 0 {
        eprintln!("note: this drive has no sparse file support, so starting may be slow");
    }
    Ok(())
}

/// Make a server-supplied name safe to create inside the download folder on
/// any system.
pub fn safe_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base
        .chars()
        .map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    s = s.trim_matches([' ', '.']).to_string();
    while s.len() > 200 {
        s.pop();
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    match (s.is_empty(), device) {
        (true, _) => "download.bin".into(),
        (_, true) => format!("_{s}"),
        _ => s,
    }
}

/// `path`, or `path` with a number added if something already has that name.
pub fn unused(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|i| path.with_file_name(format!("{stem} ({i}){ext}"))).find(|p| !p.exists()).unwrap()
}

/// Replace a file in one step, so a crash leaves the old or the new version.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp)?;
    io::Write::write_all(&mut f, data)?;
    f.sync_data()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_escape_the_folder() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("..\\..\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(safe_name(".."), "download.bin");
        assert_eq!(safe_name("a<b>:c?.iso"), "a_b__c_.iso");
        assert_eq!(safe_name("nul.txt"), "_nul.txt");
        assert_eq!(safe_name("COM1"), "_COM1");
        assert_eq!(safe_name("computer.iso"), "computer.iso");
    }

    #[test]
    fn reads_back_what_was_written_out_of_order() {
        let dir = std::env::temp_dir().join(format!("braid-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = DiskFile::open(&dir.join("x"), 3_000_000).unwrap();
        f.write_at(&[7; 1000], 2_999_000).unwrap();
        f.write_at(&[1; 1000], 0).unwrap();
        let mut b = [0; 1000];
        f.read_at(&mut b, 2_999_000).unwrap();
        assert_eq!(b, [7; 1000]);
        let mut want = vec![0u8; 3_000_000];
        want[..1000].fill(1);
        want[2_999_000..].fill(7);
        assert_eq!(f.hash(0, 3_000_000).unwrap(), *blake3::hash(&want).as_bytes());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
