//! Optional embedded-sdmmc adapter. Use a dedicated directory on the SD card.
//! BlockDevice writes must finish before returning; real card power-loss
//! behaviour still needs the author-run tests. No media is opened by this module.
use crate::{
    Error,
    storage::{Catalog, FileKey, Store},
};
use embedded_sdmmc::{BlockDevice, Mode, RawDirectory, TimeSource, VolumeManager};
pub struct FatStore<'a, D: BlockDevice, T: TimeSource> {
    pub manager: &'a VolumeManager<D, T>,
    pub directory: RawDirectory,
}
impl<D: BlockDevice, T: TimeSource> Catalog for FatStore<'_, D, T> {
    fn next_generation(&mut self) -> Result<u32, Error> {
        let mut max = 0;
        self.manager
            .iterate_dir(self.directory, |entry| {
                if matches!(entry.name.extension(), b"DAT" | b"MET")
                    && entry.name.base_name().len() == 8
                    && let Ok(s) = core::str::from_utf8(entry.name.base_name())
                    && let Ok(n) = u32::from_str_radix(s, 16)
                {
                    max = max.max(n);
                }
                core::ops::ControlFlow::Continue(())
            })
            .map_err(|_| Error::Storage)?;
        max.checked_add(1).ok_or(Error::Storage)
    }
    fn generations(&mut self, after: u32, out: &mut [u32]) -> Result<usize, Error> {
        self.list(b"MET", after, out)
    }
    fn payload_generations(&mut self, after: u32, out: &mut [u32]) -> Result<usize, Error> {
        self.list(b"DAT", after, out)
    }
    fn remove(&mut self, key: FileKey) -> Result<(), Error> {
        let name = key.name();
        let name = core::str::from_utf8(&name).map_err(|_| Error::Invalid)?;
        match self.manager.delete_entry_in_dir(self.directory, name) {
            Ok(()) | Err(embedded_sdmmc::Error::NotFound) => Ok(()),
            Err(_) => Err(Error::Storage),
        }
    }
}
impl<D: BlockDevice, T: TimeSource> FatStore<'_, D, T> {
    /// Reads `len` bytes from `at` on with the file opened once, and hands
    /// each piece to `f` with its offset from `at`.
    pub fn stream(
        &mut self,
        key: FileKey,
        at: usize,
        len: usize,
        f: impl FnMut(usize, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let name = key.name();
        let name = core::str::from_utf8(&name).map_err(|_| Error::Invalid)?;
        stream(self.manager, self.directory, name, at, len, f)
    }
    fn list(&mut self, ext: &[u8; 3], after: u32, out: &mut [u32]) -> Result<usize, Error> {
        let mut n = 0;
        self.manager
            .iterate_dir(self.directory, |entry| {
                if entry.name.extension() == ext
                    && entry.name.base_name().len() == 8
                    && let Ok(s) = core::str::from_utf8(entry.name.base_name())
                    && let Ok(id) = u32::from_str_radix(s, 16)
                    && id > after
                {
                    if n < out.len() {
                        out[n] = id;
                        n += 1;
                        out[..n].sort_unstable();
                    } else if let Some(last) = out.last_mut()
                        && id < *last
                    {
                        *last = id;
                        out.sort_unstable();
                    }
                }
                core::ops::ControlFlow::Continue(())
            })
            .map_err(|_| Error::Storage)?;
        Ok(n)
    }
}
impl<D: BlockDevice, T: TimeSource> Store for FatStore<'_, D, T> {
    fn create(&mut self, key: FileKey) -> Result<(), Error> {
        let name = key.name();
        let name = core::str::from_utf8(&name).map_err(|_| Error::Invalid)?;
        let f = self
            .manager
            .open_file_in_dir(self.directory, name, Mode::ReadWriteCreate)
            .map_err(|_| Error::Storage)?;
        self.manager.close_file(f).map_err(|_| Error::Storage)
    }
    fn append(&mut self, key: FileKey, bytes: &[u8]) -> Result<(), Error> {
        let name = key.name();
        let name = core::str::from_utf8(&name).map_err(|_| Error::Invalid)?;
        let f = self
            .manager
            .open_file_in_dir(self.directory, name, Mode::ReadWriteAppend)
            .map_err(|_| Error::Storage)?;
        let result = self.manager.write(f, bytes).map_err(|_| Error::Storage);
        let close = self.manager.close_file(f).map_err(|_| Error::Storage);
        result.and(close)
    }
    fn sync(&mut self, _key: FileKey) -> Result<(), Error> {
        Ok(())
    } // append closes and flushes each write
    fn len(&mut self, key: FileKey) -> Result<usize, Error> {
        let name = key.name();
        let entry = self
            .manager
            .find_directory_entry(
                self.directory,
                core::str::from_utf8(&name).map_err(|_| Error::Invalid)?,
            )
            .map_err(|_| Error::Storage)?;
        Ok(entry.size as usize)
    }
    fn read(&mut self, key: FileKey, offset: usize, out: &mut [u8]) -> Result<usize, Error> {
        let name = key.name();
        let f = self
            .manager
            .open_file_in_dir(
                self.directory,
                core::str::from_utf8(&name).map_err(|_| Error::Invalid)?,
                Mode::ReadOnly,
            )
            .map_err(|_| Error::Storage)?;
        let result = self
            .manager
            .file_seek_from_start(f, u32::try_from(offset).map_err(|_| Error::TooLarge)?)
            .and_then(|()| self.manager.read(f, out))
            .map_err(|_| Error::Storage);
        let close = self.manager.close_file(f).map_err(|_| Error::Storage);
        match (result, close) {
            (Ok(n), Ok(())) => Ok(n),
            (Err(e), _) | (_, Err(e)) => Err(e),
        }
    }
}

/// Reads part of a file in pieces that end where the card's blocks do, with
/// the file opened once. `read` in a loop opens it, and follows its cluster
/// chain, for each piece.
fn stream<D, T, const DIRS: usize, const FILES: usize, const VOLUMES: usize>(
    manager: &VolumeManager<D, T, DIRS, FILES, VOLUMES>,
    directory: RawDirectory,
    name: &str,
    at: usize,
    len: usize,
    mut f: impl FnMut(usize, &[u8]) -> Result<(), Error>,
) -> Result<(), Error>
where
    D: BlockDevice,
    T: TimeSource,
{
    let file = manager
        .open_file_in_dir(directory, name, Mode::ReadOnly)
        .map_err(|_| Error::Storage)?;
    let r = (|| {
        manager
            .file_seek_from_start(file, u32::try_from(at).map_err(|_| Error::Invalid)?)
            .map_err(|_| Error::Corrupt)?;
        let mut b = [0; 512];
        let mut done = 0;
        while done < len {
            let want = (b.len() - (at + done) % b.len()).min(len - done);
            let n = manager
                .read(file, &mut b[..want])
                .map_err(|_| Error::Storage)?;
            if n == 0 {
                return Err(Error::Corrupt);
            }
            f(done, &b[..n])?;
            done += n;
        }
        Ok(())
    })();
    let close = manager.close_file(file).map_err(|_| Error::Storage);
    r.and(close)
}

/// The files of a deck directory on the card. Writes are gathered into whole
/// 512-byte blocks, so a download in odd pieces does not rewrite each block
/// several times.
pub struct FatFiles<
    'a,
    D: BlockDevice,
    T: TimeSource,
    const DIRS: usize,
    const FILES: usize,
    const VOLUMES: usize,
> {
    manager: &'a VolumeManager<D, T, DIRS, FILES, VOLUMES>,
    directory: RawDirectory,
    open: Option<embedded_sdmmc::RawFile>,
    block: [u8; 512],
    filled: usize,
}
impl<'a, D: BlockDevice, T: TimeSource, const DIRS: usize, const FILES: usize, const VOLUMES: usize>
    FatFiles<'a, D, T, DIRS, FILES, VOLUMES>
{
    pub fn new(
        manager: &'a VolumeManager<D, T, DIRS, FILES, VOLUMES>,
        directory: RawDirectory,
    ) -> Self {
        Self {
            manager,
            directory,
            open: None,
            block: [0; 512],
            filled: 0,
        }
    }
    /// Reads `len` bytes from `at` on with the file opened once, and hands
    /// each piece to `f` with its offset from `at`.
    pub fn stream(
        &mut self,
        name: &str,
        at: usize,
        len: usize,
        f: impl FnMut(usize, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        stream(self.manager, self.directory, name, at, len, f)
    }
    fn flush(&mut self) -> Result<(), Error> {
        let f = self.open.ok_or(Error::Storage)?;
        let n = core::mem::take(&mut self.filled);
        self.manager
            .write(f, &self.block[..n])
            .map_err(|_| Error::Storage)
    }
}
impl<D: BlockDevice, T: TimeSource, const DIRS: usize, const FILES: usize, const VOLUMES: usize>
    crate::decks::Files for FatFiles<'_, D, T, DIRS, FILES, VOLUMES>
{
    fn len(&mut self, name: &str) -> Result<Option<usize>, Error> {
        match self.manager.find_directory_entry(self.directory, name) {
            Ok(e) => Ok(Some(e.size as usize)),
            Err(embedded_sdmmc::Error::NotFound) => Ok(None),
            Err(_) => Err(Error::Storage),
        }
    }
    fn read(&mut self, name: &str, at: usize, out: &mut [u8]) -> Result<usize, Error> {
        let f = self
            .manager
            .open_file_in_dir(self.directory, name, Mode::ReadOnly)
            .map_err(|_| Error::Storage)?;
        let r = u32::try_from(at)
            .ok()
            .and_then(|at| self.manager.file_seek_from_start(f, at).ok())
            .ok_or(Error::Storage)
            .and_then(|()| self.manager.read(f, out).map_err(|_| Error::Storage));
        let close = self.manager.close_file(f).map_err(|_| Error::Storage);
        r.and_then(|n| close.map(|()| n))
    }
    fn create(&mut self, name: &str) -> Result<(), Error> {
        // A transfer that failed may have left its file open.
        if let Some(f) = self.open.take() {
            let _ = self.manager.close_file(f);
        }
        self.filled = 0;
        self.open = Some(
            self.manager
                .open_file_in_dir(self.directory, name, Mode::ReadWriteCreateOrTruncate)
                .map_err(|_| Error::Storage)?,
        );
        Ok(())
    }
    fn write(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        while !bytes.is_empty() {
            let n = bytes.len().min(self.block.len() - self.filled);
            self.block[self.filled..self.filled + n].copy_from_slice(&bytes[..n]);
            self.filled += n;
            bytes = &bytes[n..];
            if self.filled == self.block.len() {
                self.flush()?;
            }
        }
        Ok(())
    }
    fn close(&mut self) -> Result<(), Error> {
        if self.open.is_none() {
            return Ok(());
        }
        let flushed = self.flush();
        let f = self.open.take().ok_or(Error::Storage)?;
        let closed = self.manager.close_file(f).map_err(|_| Error::Storage);
        flushed.and(closed)
    }
    fn remove(&mut self, name: &str) -> Result<(), Error> {
        match self.manager.delete_entry_in_dir(self.directory, name) {
            Ok(()) | Err(embedded_sdmmc::Error::NotFound) => Ok(()),
            Err(_) => Err(Error::Storage),
        }
    }
    fn each(&mut self, f: &mut dyn FnMut(&str, usize)) -> Result<(), Error> {
        self.manager
            .iterate_dir(self.directory, |e| {
                if !e.attributes.is_directory() && !e.attributes.is_volume() {
                    let (base, ext) = (e.name.base_name(), e.name.extension());
                    let mut b = [0u8; 12];
                    let n = base.len() + 1 + ext.len();
                    if n <= b.len() {
                        b[..base.len()].copy_from_slice(base);
                        b[base.len()] = b'.';
                        b[base.len() + 1..n].copy_from_slice(ext);
                        if let Ok(name) = core::str::from_utf8(&b[..n]) {
                            f(name, e.size as usize);
                        }
                    }
                }
                core::ops::ControlFlow::Continue(())
            })
            .map_err(|_| Error::Storage)
    }
}
