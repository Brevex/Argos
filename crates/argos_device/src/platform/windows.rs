//! Windows: disks through `CreateFileW` on `\\.\PhysicalDriveN`, their storage
//! ioctls, and the volumes that are on them.
//!
//! The `unsafe` opens a handle, asks a driver and walks the volumes. From there
//! on a disk is a `File`, and reading it is safe code.
//!
//! The drives are tried one by one, and the volumes say which drives they are
//! on, which is how a scan of `\\.\PhysicalDrive0` learns that `C:` is mounted
//! on it. Both open handles with no rights at all, which Windows lets anybody
//! do. Reading a drive takes an administrator, and the list is there to decide
//! what to read.

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE, MAX_PATH};
use windows_sys::Win32::Storage::FileSystem::{
    BusTypeFileBackedVirtual, CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumeInformationW,
    GetVolumePathNamesForVolumeNameW, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, DEVICE_TRIM_DESCRIPTOR, DISK_EXTENT, DISK_GEOMETRY,
    GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY, IOCTL_DISK_GET_LENGTH_INFO,
    IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR,
    STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY, StorageAccessAlignmentProperty,
    StorageDeviceProperty, StorageDeviceSeekPenaltyProperty, StorageDeviceTrimProperty,
    VOLUME_DISK_EXTENTS,
};
use windows_sys::Win32::System::SystemServices::FILE_READ_ONLY_VOLUME;

use crate::disks::{
    self, BackedMount, DeviceInfo, MountPoint, NodeKind, Overlap, canonical_node,
    is_loopback_share, node_kind, windows_drive_index, windows_drive_path, windows_mount_point,
};
use crate::{AlignedBuffer, DeviceClass, Geometry, MediumInfo, SectorSize, TrimState};

/// A physical drive opened `GENERIC_READ`, past the system's cache
/// (`FILE_FLAG_NO_BUFFERING`, as `O_DIRECT` on Linux). A sweep of a whole disk
/// would push everything else out of it.
#[derive(Debug)]
pub(crate) struct Disk {
    file: File,
    pub(crate) info: MediumInfo,
    /// Where reads land, since unbuffered ones need memory aligned to a sector.
    buffer: AlignedBuffer,
}

impl Disk {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        if !disks::is_device(path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "it is not a disk",
            ));
        }
        let file = File::from(open_handle(path, GENERIC_READ, FILE_FLAG_NO_BUFFERING)?);
        let reported = logical_sector_bytes(&file)?;
        let sector_size = SectorSize::new(reported)
            .ok_or_else(|| io::Error::other(format!("its sectors are of {reported} bytes")))?;
        // A volume can begin within a sector of its drive, and this would not say so.
        let physical = physical_sector_bytes(&file)
            .filter(|_| node_kind(path) == Some(NodeKind::WholeDisk))
            .and_then(SectorSize::new);
        let info = MediumInfo {
            geometry: Geometry::new(sector_size, device_size_bytes(&file)?),
            physical_sector: physical.unwrap_or(sector_size),
            // Several USB bridges and every virtual disk leave these two
            // unanswered. A rotational disk has a seek penalty.
            class: DeviceClass::from_rotational(has_seek_penalty(&file)),
            trim: TrimState::from_flag(is_trim_enabled(&file)),
        };
        Ok(Self {
            file,
            info,
            buffer: AlignedBuffer::default(),
        })
    }

    pub(crate) fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let sector_bytes = self.info.geometry.sector_size().get() as usize;
        let aligned = self.buffer.aligned(buf.len(), sector_bytes);
        read_exact_at(&self.file, aligned, offset)?;
        buf.copy_from_slice(aligned);
        Ok(())
    }
}

/// Reads exactly `buf.len()` bytes at `offset`.
///
/// `seek_read` may return fewer than asked, so it is asked again. None at all
/// is the medium ending early, which is an error, because the range was checked
/// against its geometry.
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the device ended inside a range its geometry said it held",
                ));
            }
            Ok(read) => {
                buf = &mut buf[read..];
                offset = offset.saturating_add(read as u64);
            }
            Err(source) if source.kind() == io::ErrorKind::Interrupted => {}
            Err(source) => return Err(source),
        }
    }
    Ok(())
}

/// Opens what exists at `path` with the rights of `access`, which are to read
/// or none at all.
///
/// `FILE_SHARE_WRITE` gives this handle no right. It lets others keep theirs,
/// and Windows holds every disk with a mounted volume open for writing.
fn open_handle(path: &Path, access: u32, flags: u32) -> io::Result<OwnedHandle> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a null-terminated UTF-16 string that outlives the call,
    // which is all `CreateFileW` requires of the name. Every other argument is
    // a number or null, and null is documented for the security attributes and
    // the template. The system keeps nothing but the handle it returns.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is an open handle that `CreateFileW` just returned and
    // nothing else holds; the sentinel and null were refused above.
    // `OwnedHandle` closes it once.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.cast()) })
}

/// Total addressable length of the device behind `file`, in bytes.
fn device_size_bytes(file: &File) -> io::Result<u64> {
    let mut reply = [0_u8; size_of::<GET_LENGTH_INFORMATION>()];
    send_ioctl(file, IOCTL_DISK_GET_LENGTH_INFO, &[], &mut reply)?;
    let at = std::mem::offset_of!(GET_LENGTH_INFORMATION, Length);
    let length = read_i64(&reply, at)
        .ok_or_else(|| io::Error::other("the storage driver answered a short length reply"))?;
    u64::try_from(length).map_err(|_negative| {
        io::Error::other("the storage driver reported a negative device length")
    })
}

/// Logical sector size of the device behind `file`, in bytes.
fn logical_sector_bytes(file: &File) -> io::Result<u32> {
    let mut reply = [0_u8; size_of::<DISK_GEOMETRY>()];
    send_ioctl(file, IOCTL_DISK_GET_DRIVE_GEOMETRY, &[], &mut reply)?;
    let at = std::mem::offset_of!(DISK_GEOMETRY, BytesPerSector);
    read_u32(&reply, at)
        .ok_or_else(|| io::Error::other("the storage driver answered a short geometry reply"))
}

/// Size of the sectors that the drive behind `file` really has, in bytes, when the driver
/// will say and the first of them begins where the drive does.
fn physical_sector_bytes(file: &File) -> Option<u32> {
    let mut reply = [0_u8; size_of::<STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR>()];
    let query = property_query(StorageAccessAlignmentProperty);
    send_ioctl(file, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut reply).ok()?;
    let offset = std::mem::offset_of!(
        STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR,
        BytesOffsetForSectorAlignment
    );
    let size = std::mem::offset_of!(STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR, BytesPerPhysicalSector);
    read_u32(&reply, size).filter(|_| read_u32(&reply, offset) == Some(0))
}

/// Whether the medium incurs a seek penalty, when the driver will say.
fn has_seek_penalty(file: &File) -> Option<bool> {
    let mut reply = [0_u8; size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>()];
    let query = property_query(StorageDeviceSeekPenaltyProperty);
    send_ioctl(file, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut reply).ok()?;
    let at = std::mem::offset_of!(DEVICE_SEEK_PENALTY_DESCRIPTOR, IncursSeekPenalty);
    read_boolean(&reply, at)
}

/// Whether the medium reports TRIM enabled, when the driver will say.
fn is_trim_enabled(file: &File) -> Option<bool> {
    let mut reply = [0_u8; size_of::<DEVICE_TRIM_DESCRIPTOR>()];
    let query = property_query(StorageDeviceTrimProperty);
    send_ioctl(file, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut reply).ok()?;
    let at = std::mem::offset_of!(DEVICE_TRIM_DESCRIPTOR, TrimEnabled);
    read_boolean(&reply, at)
}

/// A standard-query descriptor request for `property`, as its wire bytes.
fn property_query(property: i32) -> [u8; size_of::<STORAGE_PROPERTY_QUERY>()] {
    let mut query = [0_u8; size_of::<STORAGE_PROPERTY_QUERY>()];
    let property_at = std::mem::offset_of!(STORAGE_PROPERTY_QUERY, PropertyId);
    let query_at = std::mem::offset_of!(STORAGE_PROPERTY_QUERY, QueryType);
    query[property_at..property_at + 4].copy_from_slice(&property.to_le_bytes());
    query[query_at..query_at + 4].copy_from_slice(&PropertyStandardQuery.to_le_bytes());
    query
}

/// Issues `code` on `file`, sending `input` and filling `reply`.
///
/// Both are plain bytes, and callers read each field at its offset. A generic
/// over the type of the reply would be unsound:
/// `DEVICE_SEEK_PENALTY_DESCRIPTOR` and `DEVICE_TRIM_DESCRIPTOR` hold a Win32
/// `BOOLEAN`, of which any byte but zero is true, and the bindings make it a
/// `bool`, which may only be 0 or 1. A driver may answer `0xFF` (`M-UNSOUND`).
///
/// The reply has to fill the buffer. What a shorter one leaves are the zeros
/// the buffer began with, and nothing the medium said.
fn send_ioctl(file: &File, code: u32, input: &[u8], reply: &mut [u8]) -> io::Result<usize> {
    let mut returned: u32 = 0;
    let input_len = u32::try_from(input.len())
        .map_err(|_too_large| io::Error::other("ioctl input does not fit a u32 length"))?;
    let reply_len = u32::try_from(reply.len())
        .map_err(|_too_large| io::Error::other("ioctl reply does not fit a u32 length"))?;

    // SAFETY: the handle is open for the call. Each pointer goes with the
    // length of the slice it comes from, `input` to be read and `reply` to be
    // written, and both outlive the call. `returned` is a live `u32`. The
    // overlapped pointer is null, so the call is synchronous and keeps none of
    // them.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle().cast(),
            code,
            input.as_ptr().cast(),
            input_len,
            reply.as_mut_ptr().cast(),
            reply_len,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if returned < reply_len {
        return Err(io::Error::other(format!(
            "the storage driver answered {returned} bytes where the reply needs {reply_len}"
        )));
    }
    Ok(returned as usize)
}

/// A Win32 `BOOLEAN` at `offset`: one byte, any non-zero value meaning true.
fn read_boolean(buffer: &[u8], offset: usize) -> Option<bool> {
    buffer.get(offset).map(|byte| *byte != 0)
}

/// A little-endian `u32` at `offset`, when the buffer holds one there.
fn read_u32(buffer: &[u8], offset: usize) -> Option<u32> {
    let bytes = buffer.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// A little-endian `i64` at `offset`, when the buffer holds one there.
fn read_i64(buffer: &[u8], offset: usize) -> Option<i64> {
    let bytes = buffer.get(offset..offset.checked_add(8)?)?;
    Some(i64::from_le_bytes(bytes.try_into().ok()?))
}

/// Highest drive number tried. All of them are, because a missing number does
/// not mean that the ones above it are missing. Each costs one open.
const MAX_PHYSICAL_DRIVE: u32 = 64;

/// Bytes of the `VOLUME_DISK_EXTENTS` head, before its extent array.
const EXTENTS_HEADER_BYTES: usize = size_of::<VOLUME_DISK_EXTENTS>();

/// Bytes of one `DISK_EXTENT` record.
const EXTENT_BYTES: usize = size_of::<DISK_EXTENT>();

/// Most disks one volume may say it lies on. One on more than this is a storage
/// space, and the first few are enough to warn that it is mounted
/// (`A-BOUNDED-ALLOC`).
const MAX_VOLUME_EXTENTS: usize = 16;

/// Length of the buffer for a volume name, in UTF-16 units, which is what the
/// calls count.
const VOLUME_NAME_UNITS: u32 = MAX_PATH;

pub(crate) fn list() -> Vec<DeviceInfo> {
    (0..MAX_PHYSICAL_DRIVE)
        .map(windows_drive_path)
        .filter(|path| query_handle(path).is_some())
        .map(|path| DeviceInfo {
            path,
            kind: NodeKind::WholeDisk,
            // Both take a handle that can read, and so an administrator. The
            // list must not.
            capacity_bytes: None,
            class: DeviceClass::Unknown,
            trim: TrimState::Unknown,
            mounts: Vec::new(),
            model: None,
        })
        .collect()
}

/// Each place a volume is mounted, which is on the drives of the volume. A drive
/// letter opens the volume as well.
pub(crate) fn list_mounts() -> Vec<BackedMount> {
    let mut found = Vec::new();
    for volume in list_volumes() {
        let letters = volume
            .mount_points
            .iter()
            .map(|point| PathBuf::from(format!(r"\\.\{}", point.trim_end_matches('\\'))));
        let devices: BTreeSet<PathBuf> = drive_paths(&volume.disks)
            .into_iter()
            .chain(letters)
            .map(|path| canonical_node(&path))
            .collect();
        found.extend(volume.mount_points.iter().map(|target| BackedMount {
            backing_devices: devices.clone(),
            point: MountPoint {
                source: PathBuf::from(&volume.name),
                target: PathBuf::from(target),
                read_only: volume.read_only,
            },
        }));
    }
    found
}

pub(crate) fn overlap(source: &Path, out: &Path) -> Overlap {
    let medium = match windows_drive_index(source) {
        Some(index) => vec![index],
        None => volume_disks(source),
    };
    let out = out.to_string_lossy();
    let (destination, is_complete) = if let Some(share) = out.strip_prefix(r"\\?\UNC\") {
        (Vec::new(), !is_loopback_share(share))
    } else {
        let volumes = list_volumes();
        let mount_points = volumes
            .iter()
            .flat_map(|volume| &volume.mount_points)
            .map(String::as_str);
        let point = windows_mount_point(&out, mount_points);
        let disks = volumes
            .iter()
            .find(|volume| {
                volume
                    .mount_points
                    .iter()
                    .any(|own| Some(own.as_str()) == point)
            })
            .map_or_else(Vec::new, |volume| volume.disks.clone());
        let is_complete = !disks.is_empty() && !disks.iter().any(|index| is_disk_image(*index));
        (disks, is_complete)
    };
    Overlap::compare(
        &drive_paths(&medium),
        &drive_paths(&destination),
        is_complete,
    )
}

/// The paths that open the drives numbered `indices`.
fn drive_paths(indices: &[u32]) -> BTreeSet<PathBuf> {
    indices
        .iter()
        .map(|index| windows_drive_path(*index))
        .collect()
}

/// Whether drive `index` is an image file attached as one. Its file is on
/// another drive, and this request does not say which.
fn is_disk_image(index: u32) -> bool {
    let Some(handle) = query_handle(&windows_drive_path(index)) else {
        return false;
    };
    let mut reply = [0_u8; size_of::<STORAGE_DEVICE_DESCRIPTOR>()];
    let query = property_query(StorageDeviceProperty);
    let bus_at = std::mem::offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType);
    send_ioctl(&handle, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut reply)
        .is_ok_and(|_| read_u32(&reply, bus_at) == Some(BusTypeFileBackedVirtual.cast_unsigned()))
}

/// One volume the OS knows, and where it lives.
struct Volume {
    /// The `\\?\Volume{GUID}\` name.
    name: String,
    /// Physical drive indices the volume occupies.
    disks: Vec<u32>,
    /// Drive letters and mounted folders it is reachable through.
    mount_points: Vec<String>,
    /// Whether the volume is mounted read-only.
    read_only: bool,
}

/// Opens `path` to ask questions of it: no read, no write, no access at all.
fn query_handle(path: &Path) -> Option<File> {
    open_handle(path, 0, 0).ok().map(File::from)
}

/// Every volume the OS knows, with its disks and mount points.
fn list_volumes() -> Vec<Volume> {
    let mut volumes = Vec::new();
    let mut name = [0_u16; VOLUME_NAME_UNITS as usize];

    // SAFETY: `name` is a live buffer of the length passed. The call writes a
    // null-terminated name into it and returns a search handle or the sentinel.
    let search = unsafe { FindFirstVolumeW(name.as_mut_ptr(), VOLUME_NAME_UNITS) };
    if search == INVALID_HANDLE_VALUE || search.is_null() {
        return volumes;
    }

    loop {
        if let Some(volume) = describe_volume(&name) {
            volumes.push(volume);
        }
        // SAFETY: `search` is the open handle from `FindFirstVolumeW`, and
        // `name` a live buffer of the length passed.
        let more = unsafe { FindNextVolumeW(search, name.as_mut_ptr(), VOLUME_NAME_UNITS) };
        if more == 0 {
            break;
        }
    }
    // SAFETY: `search` is the open handle from `FindFirstVolumeW`, and is not
    // used again.
    unsafe { FindVolumeClose(search) };
    volumes
}

/// What one volume name resolves to.
fn describe_volume(name: &[u16]) -> Option<Volume> {
    let text = from_wide(name);
    if text.is_empty() {
        return None;
    }

    // This request takes the name without its backslash, and
    // `GetVolumePathNamesForVolumeNameW` with it.
    let disks = volume_disks(Path::new(text.trim_end_matches('\\')));
    Some(Volume {
        mount_points: volume_mount_points(&text),
        read_only: volume_is_read_only(&text),
        name: text,
        disks,
    })
}

/// Physical drive indices the volume at `path` occupies.
fn volume_disks(path: &Path) -> Vec<u32> {
    let Some(handle) = query_handle(path) else {
        return Vec::new();
    };

    // `VOLUME_DISK_EXTENTS` is a count and as many `DISK_EXTENT`s. Each field
    // is read at its offset.
    let mut buffer = vec![0_u8; EXTENTS_HEADER_BYTES + MAX_VOLUME_EXTENTS * EXTENT_BYTES];
    let mut returned: u32 = 0;

    // SAFETY: the handle is open for the call. The input is null with a length
    // of zero, which this request takes. The output is `buffer` with its own
    // length, and outlives the call; `returned` is a live `u32`. The overlapped
    // pointer is null, so the call is synchronous and keeps none of them.
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle().cast(),
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            std::ptr::null(),
            0,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len()).unwrap_or(u32::MAX),
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    // A count read from an answer that short would be the zeros of the buffer,
    // and put the volume on disk zero.
    if ok == 0 || (returned as usize) < EXTENTS_HEADER_BYTES {
        return Vec::new();
    }

    let count_at = std::mem::offset_of!(VOLUME_DISK_EXTENTS, NumberOfDiskExtents);
    let extents_at = std::mem::offset_of!(VOLUME_DISK_EXTENTS, Extents);
    let disk_at = std::mem::offset_of!(DISK_EXTENT, DiskNumber);

    let Some(count) = read_u32(&buffer, count_at) else {
        return Vec::new();
    };
    let count = (count as usize).min(MAX_VOLUME_EXTENTS);
    (0..count)
        .filter_map(|index| read_u32(&buffer, extents_at + index * EXTENT_BYTES + disk_at))
        .collect()
}

/// Drive letters and mounted folders the volume is reachable through.
fn volume_mount_points(volume: &str) -> Vec<String> {
    let wide_name = to_wide(volume);
    let mut buffer = vec![0_u16; 1024];
    let mut needed: u32 = 0;

    // SAFETY: the name is a null-terminated UTF-16 string, and `buffer` goes
    // with its own length; both outlive the call. `needed` is a live `u32`.
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(
            wide_name.as_ptr(),
            buffer.as_mut_ptr(),
            u32::try_from(buffer.len()).unwrap_or(u32::MAX),
            &raw mut needed,
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    // Null-terminated strings, and an empty one at the end. A volume that is
    // mounted nowhere has none.
    buffer
        .split(|unit| *unit == 0)
        .take_while(|part| !part.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Whether the volume is mounted read-only.
fn volume_is_read_only(volume: &str) -> bool {
    let wide_name = to_wide(volume);
    let mut flags: u32 = 0;
    // SAFETY: the name is a null-terminated UTF-16 string that outlives the
    // call. The buffers are null with a length of zero, which is documented for
    // what a caller does not want, and `flags` is a live `u32`.
    let ok = unsafe {
        GetVolumeInformationW(
            wide_name.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    ok != 0 && flags & FILE_READ_ONLY_VOLUME != 0
}

/// A null-terminated UTF-16 encoding of `text`.
fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The string in a null-terminated UTF-16 buffer.
fn from_wide(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}
