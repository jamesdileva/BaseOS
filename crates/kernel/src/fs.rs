//! S14 slice 1 — minimal native filesystem skeleton (host-testable, `core`-only).
//!
//! The smallest on-disk shape that can round-trip a single file: a block-0
//! superblock (magic + layout version + checksum) and one file data block,
//! mounted over the real [`BlockDevice`](crate::block::BlockDevice) contract
//! so the host path exercises the same interface the NVMe backend
//! implements.
//!
//! Deliberately out of scope this slice: directories, allocation, multiple
//! files, and crash consistency. The point is to pin the on-disk framing
//! and the fail-closed mount rules before those layers can lean on them.
//!
//! Failure model (fail-closed, never panics, no partial mount):
//! - Device `block_size != 512` → [`FsError::UnsupportedBlockSize`]. The
//!   superblock framing is defined over 512-byte LBAs; a 4 KiB-LBA device
//!   fails loud instead of silently mis-framing metadata.
//! - A device too small for `superblock + one data block` → [`FsError::Truncated`].
//! - Bad magic → [`FsError::BadMagic`]; unknown layout version →
//!   [`FsError::UnsupportedVersion`]; checksum mismatch → [`FsError::BadChecksum`].
//! - A `file_start_lba` other than the fixed [`FILE_DATA_LBA`] → [`FsError::BadFileStart`].
//!   I/O uses the fixed [`FILE_DATA_LBA`]; decode pins the field to it so on-disk
//!   metadata cannot silently disagree, and a checksum-valid wrong start is
//!   rejected rather than ignored.
//! - A file larger than one block → [`FsError::FileTooLarge`] (no mutation);
//!   a read buffer shorter than the file → [`FsError::BufferTooSmall`].
//!
//! Write atomicity: [`FileSystem::write_file`] overwrites the data block and
//! then flushes the superblock. It is explicitly **non-atomic** in slice 1 —
//! a flush failure after the data write can leave the new bytes in the data
//! block (and the in-memory length already updated) while the on-disk
//! superblock still holds the old length. Crash consistency is out of scope
//! until a later slice; the only no-mutation guarantee here is for
//! `FileTooLarge`.
//!
//! All on-disk integers are little-endian (`*_to/from_le_bytes`) so the
//! layout is endianness-pinned, not host-dependent.

use crate::block::{BlockDevice, BlockError, BLOCK_SIZE};

/// Superblock magic: LE bytes `42 53 46 53` = ASCII `"BSFS"`.
pub const FS_MAGIC: u32 = 0x5346_5342;

/// On-disk layout version understood by this build.
pub const LAYOUT_VERSION: u16 = 1;

/// LBA holding the superblock.
pub const SUPERBLOCK_LBA: u64 = 0;

/// LBA holding the single file's data block.
pub const FILE_DATA_LBA: u64 = 1;

/// Blocks required for the smallest valid filesystem (superblock + file).
pub const MIN_DEVICE_BLOCKS: u64 = 2;

/// Serialized superblock size in bytes (one whole 512-byte LBA).
pub const SUPERBLOCK_BYTES: usize = BLOCK_SIZE;

/// Filesystem operation failure (never panics; no mutation on refuse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    /// The underlying block device refused the transfer.
    Device(BlockError),
    /// The device block size is not the 512-byte size this layout pins.
    UnsupportedBlockSize,
    /// Too few blocks (or the metadata range runs past the device).
    Truncated,
    /// Superblock magic does not match [`FS_MAGIC`].
    BadMagic,
    /// Superblock layout version is not [`LAYOUT_VERSION`].
    UnsupportedVersion,
    /// Superblock checksum does not match its header bytes.
    BadChecksum,
    /// Superblock `file_start_lba` is not the fixed [`FILE_DATA_LBA`] this
    /// layout pins. I/O uses the fixed [`FILE_DATA_LBA`]; the decode pin keeps
    /// on-disk metadata from silently disagreeing with which block I/O touches.
    BadFileStart,
    /// A write larger than one file block was requested (no mutation).
    FileTooLarge,
    /// The caller's read buffer is smaller than the file.
    BufferTooSmall,
}

/// Decoded superblock metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superblock {
    /// On-disk layout version (always [`LAYOUT_VERSION`] for a valid mount).
    pub version: u16,
    /// Block size this filesystem was framed with.
    pub block_size: u16,
    /// LBA of the single file's data block.
    pub file_start_lba: u32,
    /// File length in bytes (`<=` one block).
    pub file_len: u32,
}

/// FNV-1a 32-bit over the header bytes (checked on mount, written on flush).
fn checksum(bytes: &[u8]) -> u32 {
    let mut hash = 0x811C_9DC5u32;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Byte offset helpers keep the on-disk field layout in one place.
const OFF_MAGIC: usize = 0;
const OFF_VERSION: usize = 4;
const OFF_BLOCK_SIZE: usize = 8;
const OFF_FILE_START: usize = 12;
const OFF_FILE_LEN: usize = 16;
const OFF_CHECKSUM: usize = 20;
/// Header bytes covered by the checksum (everything before the checksum).
const CHECKSUM_SPAN: usize = OFF_CHECKSUM;

fn read_u16(raw: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([raw[off], raw[off + 1]])
}

fn read_u32(raw: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])
}

impl Superblock {
    /// A fresh, empty single-file filesystem superblock.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            version: LAYOUT_VERSION,
            block_size: BLOCK_SIZE as u16,
            file_start_lba: FILE_DATA_LBA as u32,
            file_len: 0,
        }
    }

    /// Serialize to one 512-byte LBA (little-endian, then checksum).
    #[must_use]
    pub fn encode(&self) -> [u8; SUPERBLOCK_BYTES] {
        let mut raw = [0u8; SUPERBLOCK_BYTES];
        raw[OFF_MAGIC..OFF_MAGIC + 4].copy_from_slice(&FS_MAGIC.to_le_bytes());
        raw[OFF_VERSION..OFF_VERSION + 2].copy_from_slice(&self.version.to_le_bytes());
        raw[OFF_BLOCK_SIZE..OFF_BLOCK_SIZE + 2].copy_from_slice(&self.block_size.to_le_bytes());
        raw[OFF_FILE_START..OFF_FILE_START + 4].copy_from_slice(&self.file_start_lba.to_le_bytes());
        raw[OFF_FILE_LEN..OFF_FILE_LEN + 4].copy_from_slice(&self.file_len.to_le_bytes());
        let sum = checksum(&raw[..CHECKSUM_SPAN]);
        raw[OFF_CHECKSUM..OFF_CHECKSUM + 4].copy_from_slice(&sum.to_le_bytes());
        raw
    }

    /// Decode and validate one raw LBA.
    ///
    /// Fails closed on truncation, bad magic, unknown version, or a
    /// checksum mismatch, in that order, so an unknown-version image is
    /// reported as [`FsError::UnsupportedVersion`] rather than a checksum
    /// error.
    pub fn decode(raw: &[u8]) -> Result<Self, FsError> {
        if raw.len() < CHECKSUM_SPAN + 4 {
            return Err(FsError::Truncated);
        }
        if read_u32(raw, OFF_MAGIC) != FS_MAGIC {
            return Err(FsError::BadMagic);
        }
        if read_u16(raw, OFF_VERSION) != LAYOUT_VERSION {
            return Err(FsError::UnsupportedVersion);
        }
        if checksum(&raw[..CHECKSUM_SPAN]) != read_u32(raw, OFF_CHECKSUM) {
            return Err(FsError::BadChecksum);
        }
        let block_size = read_u16(raw, OFF_BLOCK_SIZE);
        if usize::from(block_size) != BLOCK_SIZE {
            return Err(FsError::UnsupportedBlockSize);
        }
        let file_start_lba = read_u32(raw, OFF_FILE_START);
        if file_start_lba != FILE_DATA_LBA as u32 {
            return Err(FsError::BadFileStart);
        }
        let file_len = read_u32(raw, OFF_FILE_LEN);
        if file_len as usize > BLOCK_SIZE {
            return Err(FsError::Truncated);
        }
        Ok(Self {
            version: read_u16(raw, OFF_VERSION),
            block_size,
            file_start_lba,
            file_len,
        })
    }
}

impl Default for Superblock {
    fn default() -> Self {
        Self::new()
    }
}

/// Mount interface: single-file operations over the [`BlockDevice`] contract.
pub trait FileSystem {
    /// Decoded superblock metadata.
    fn superblock(&self) -> Superblock;

    /// Current file length in bytes.
    fn file_len(&self) -> usize;

    /// Create (or replace) the file with `data` (at most one block).
    fn create_file(&mut self, data: &[u8]) -> Result<(), FsError>;

    /// Write the file contents (alias of [`Self::create_file`] semantics).
    ///
    /// Non-atomic in slice 1: the data block is overwritten before the
    /// superblock is flushed, so a flush failure can leave the new bytes on
    /// disk while metadata lags. See the module-level atomicity note.
    fn write_file(&mut self, data: &[u8]) -> Result<(), FsError>;

    /// Copy the file into `buf`, returning the number of bytes written.
    fn read_file(&self, buf: &mut [u8]) -> Result<usize, FsError>;
}

/// A mounted filesystem owning its block device.
#[derive(Debug)]
pub struct Filesystem<D: BlockDevice> {
    device: D,
    superblock: Superblock,
}

/// Format `device` as a fresh empty filesystem and return it mounted.
pub fn format<D: BlockDevice>(device: D) -> Result<Filesystem<D>, FsError> {
    check_device(&device)?;
    let mut fs = Filesystem {
        device,
        superblock: Superblock::new(),
    };
    let empty = [0u8; BLOCK_SIZE];
    fs.device
        .write_block(FILE_DATA_LBA, &empty)
        .map_err(FsError::Device)?;
    fs.flush_superblock()?;
    Ok(fs)
}

/// Mount an existing filesystem, validating the superblock before use.
pub fn mount<D: BlockDevice>(device: D) -> Result<Filesystem<D>, FsError> {
    check_device(&device)?;
    let mut raw = [0u8; BLOCK_SIZE];
    device
        .read_block(SUPERBLOCK_LBA, &mut raw)
        .map_err(FsError::Device)?;
    let superblock = Superblock::decode(&raw)?;
    let file_end = u64::from(superblock.file_start_lba) + 1;
    if file_end > device.block_count() {
        return Err(FsError::Truncated);
    }
    Ok(Filesystem { device, superblock })
}

/// Shared mount/format geometry gate: 512-byte LBAs and room for the file.
fn check_device<D: BlockDevice>(device: &D) -> Result<(), FsError> {
    if device.block_size() != BLOCK_SIZE {
        return Err(FsError::UnsupportedBlockSize);
    }
    if device.block_count() < MIN_DEVICE_BLOCKS {
        return Err(FsError::Truncated);
    }
    Ok(())
}

impl<D: BlockDevice> Filesystem<D> {
    /// The mounted superblock metadata.
    #[must_use]
    pub fn superblock(&self) -> Superblock {
        self.superblock
    }

    /// Borrow the underlying block device.
    #[must_use]
    pub fn device(&self) -> &D {
        &self.device
    }

    /// Consume the mount and return the block device (for remount tests).
    #[must_use]
    pub fn into_device(self) -> D {
        self.device
    }

    /// Persist the current superblock to [`SUPERBLOCK_LBA`].
    fn flush_superblock(&mut self) -> Result<(), FsError> {
        let raw = self.superblock.encode();
        self.device
            .write_block(SUPERBLOCK_LBA, &raw)
            .map_err(FsError::Device)
    }
}

impl<D: BlockDevice> FileSystem for Filesystem<D> {
    fn superblock(&self) -> Superblock {
        self.superblock
    }

    fn file_len(&self) -> usize {
        self.superblock.file_len as usize
    }

    fn create_file(&mut self, data: &[u8]) -> Result<(), FsError> {
        self.write_file(data)
    }

    /// Write the file contents. Non-atomic in slice 1: the data block is
    /// overwritten, then `file_len` updated in memory, then the superblock
    /// flushed. If the flush fails, disk keeps the old metadata while the
    /// data block already holds the new bytes (partial mutation). Crash
    /// consistency is deferred; only `FileTooLarge` guarantees no mutation.
    fn write_file(&mut self, data: &[u8]) -> Result<(), FsError> {
        if data.len() > BLOCK_SIZE {
            return Err(FsError::FileTooLarge);
        }
        let mut block = [0u8; BLOCK_SIZE];
        block[..data.len()].copy_from_slice(data);
        self.device
            .write_block(FILE_DATA_LBA, &block)
            .map_err(FsError::Device)?;
        self.superblock.file_len = data.len() as u32;
        self.flush_superblock()
    }

    fn read_file(&self, buf: &mut [u8]) -> Result<usize, FsError> {
        let len = self.superblock.file_len as usize;
        if buf.len() < len {
            return Err(FsError::BufferTooSmall);
        }
        let mut block = [0u8; BLOCK_SIZE];
        self.device
            .read_block(FILE_DATA_LBA, &mut block)
            .map_err(FsError::Device)?;
        buf[..len].copy_from_slice(&block[..len]);
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::RamDisk;

    const CONTENT: &[u8] = b"hello, minimal filesystem";

    #[test]
    fn superblock_encode_decode_round_trips() {
        let sb = Superblock {
            version: LAYOUT_VERSION,
            block_size: BLOCK_SIZE as u16,
            file_start_lba: FILE_DATA_LBA as u32,
            file_len: 11,
        };
        let raw = sb.encode();
        assert_eq!(Superblock::decode(&raw), Ok(sb));
        assert_eq!(&raw[..4], b"BSFS", "magic bytes are pinned LE");
    }

    #[test]
    fn format_then_mount_then_file_round_trips() {
        let disk = RamDisk::<4>::new();
        let mut fs = format(disk).unwrap();
        assert_eq!(fs.file_len(), 0);

        fs.create_file(CONTENT).unwrap();
        assert_eq!(fs.file_len(), CONTENT.len());

        let disk = fs.into_device();
        let fs = mount(disk).unwrap();
        assert_eq!(fs.superblock().file_len as usize, CONTENT.len());

        let mut buf = [0u8; BLOCK_SIZE];
        let n = fs.read_file(&mut buf).unwrap();
        assert_eq!(n, CONTENT.len());
        assert_eq!(&buf[..n], CONTENT);

        let disk = fs.into_device();
        assert_eq!(disk.block(FILE_DATA_LBA), Some(&buf[..]));
    }

    #[test]
    fn write_file_replaces_previous_contents() {
        let mut fs = format(RamDisk::<4>::new()).unwrap();
        fs.write_file(b"first").unwrap();
        fs.write_file(b"second").unwrap();
        let mut buf = [0u8; BLOCK_SIZE];
        let n = fs.read_file(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"second");
    }

    #[test]
    fn mount_is_over_the_real_block_device_trait() {
        // A bespoke block device that is not RamDisk, to prove mount only
        // depends on the BlockDevice contract (not a fixture type).
        use core::cell::RefCell;
        struct OneFile {
            blocks: RefCell<[[u8; BLOCK_SIZE]; 2]>,
        }
        impl BlockDevice for OneFile {
            fn block_size(&self) -> usize {
                BLOCK_SIZE
            }
            fn block_count(&self) -> u64 {
                2
            }
            fn read_block(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
                let idx = usize::try_from(lba).map_err(|_| BlockError::OutOfRange)?;
                let blocks = self.blocks.borrow();
                let block = blocks.get(idx).ok_or(BlockError::OutOfRange)?;
                buf.copy_from_slice(block);
                Ok(())
            }
            fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
                let idx = usize::try_from(lba).map_err(|_| BlockError::OutOfRange)?;
                let mut blocks = self.blocks.borrow_mut();
                let block = blocks.get_mut(idx).ok_or(BlockError::OutOfRange)?;
                block.copy_from_slice(buf);
                Ok(())
            }
        }
        let device = OneFile {
            blocks: RefCell::new([[0u8; BLOCK_SIZE]; 2]),
        };
        let mut fs = format(device).unwrap();
        fs.create_file(CONTENT).unwrap();
        let mut buf = [0u8; BLOCK_SIZE];
        let n = fs.read_file(&mut buf).unwrap();
        assert_eq!(&buf[..n], CONTENT);
    }

    #[test]
    fn mount_rejects_non_512_block_size_loudly() {
        struct BigLba;
        impl BlockDevice for BigLba {
            fn block_size(&self) -> usize {
                4096
            }
            fn block_count(&self) -> u64 {
                8
            }
            fn read_block(&self, _lba: u64, _buf: &mut [u8]) -> Result<(), BlockError> {
                Err(BlockError::BufferSize)
            }
            fn write_block(&mut self, _lba: u64, _buf: &[u8]) -> Result<(), BlockError> {
                Err(BlockError::BufferSize)
            }
        }
        assert_eq!(mount(BigLba).err(), Some(FsError::UnsupportedBlockSize));
        assert_eq!(format(BigLba).err(), Some(FsError::UnsupportedBlockSize));
    }

    #[test]
    fn mount_rejects_truncated_device() {
        assert_eq!(mount(RamDisk::<1>::new()).err(), Some(FsError::Truncated));
        assert_eq!(format(RamDisk::<1>::new()).err(), Some(FsError::Truncated));
    }

    #[test]
    fn mount_rejects_zeroed_blank_device_with_bad_magic() {
        // A fresh RamDisk is all zeros: magic does not match.
        assert_eq!(mount(RamDisk::<4>::new()).err(), Some(FsError::BadMagic));
    }

    #[test]
    fn mount_rejects_corrupt_superblock_checksum() {
        let mut disk = format(RamDisk::<4>::new()).unwrap().into_device();
        let mut raw = [0u8; BLOCK_SIZE];
        disk.read_block(SUPERBLOCK_LBA, &mut raw).unwrap();
        // Flip a byte the checksum covers (file length field).
        raw[OFF_FILE_LEN] ^= 0xFF;
        disk.write_block(SUPERBLOCK_LBA, &raw).unwrap();
        assert_eq!(mount(disk).err(), Some(FsError::BadChecksum));
    }

    #[test]
    fn mount_rejects_unknown_layout_version() {
        let mut disk = format(RamDisk::<4>::new()).unwrap().into_device();
        let mut raw = [0u8; BLOCK_SIZE];
        disk.read_block(SUPERBLOCK_LBA, &mut raw).unwrap();
        raw[OFF_VERSION..OFF_VERSION + 2].copy_from_slice(&2u16.to_le_bytes());
        disk.write_block(SUPERBLOCK_LBA, &raw).unwrap();
        assert_eq!(mount(disk).err(), Some(FsError::UnsupportedVersion));
    }

    #[test]
    fn mount_rejects_wrong_file_start_lba() {
        // I/O hardcodes FILE_DATA_LBA (see read_file/write_file), so decode
        // pins file_start_lba to it. A checksum-valid but mismatched start must
        // therefore fail closed rather than mount with a metadata field that
        // I/O ignores. Both an under- and over-shoot of FILE_DATA_LBA.
        for wrong in [0u32, 2u32] {
            let disk = format(RamDisk::<4>::new()).unwrap().into_device();
            let mut sb = Superblock::decode(disk.block(SUPERBLOCK_LBA).unwrap()).unwrap();
            sb.file_start_lba = wrong;
            let raw = sb.encode();
            let mut disk = disk;
            disk.write_block(SUPERBLOCK_LBA, &raw).unwrap();
            assert_eq!(
                mount(disk).err(),
                Some(FsError::BadFileStart),
                "file_start_lba={wrong} must be rejected, not ignored"
            );
        }
    }

    #[test]
    fn write_too_large_fails_without_mutation() {
        let mut fs = format(RamDisk::<4>::new()).unwrap();
        fs.write_file(b"ok").unwrap();
        let big = [0xAAu8; BLOCK_SIZE + 1];
        assert_eq!(fs.write_file(&big), Err(FsError::FileTooLarge));
        let mut buf = [0u8; BLOCK_SIZE];
        let n = fs.read_file(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"ok", "refused write must not mutate the file");
    }

    #[test]
    fn read_into_small_buffer_fails_closed() {
        let mut fs = format(RamDisk::<4>::new()).unwrap();
        fs.write_file(CONTENT).unwrap();
        let mut small = [0u8; 4];
        assert_eq!(fs.read_file(&mut small), Err(FsError::BufferTooSmall));
    }
}
