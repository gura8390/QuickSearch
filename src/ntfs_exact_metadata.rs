// Included only inside ntfs::windows::exact_metadata. This is a helper-only,
// no-cache fallback; the ordinary raw-disk scanner never enters this module.
use super::*;
use std::{mem::size_of, ptr};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::*,
};

const FSCTL_GET_NTFS_FILE_RECORD: u32 = 0x0009_0068;
const DIRECTORY_BYTES: usize = 64 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 4096;
const MAX_DIRECTORY_PAGES: usize = 64;

struct ParentHandle(HANDLE);
impl Drop for ParentHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParentIdentity {
    volume_serial: u64,
    reference: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct Leaf {
    name: String,
    reference: u64,
}

fn path_identity(value: &str) -> String {
    engine::path_key(value.strip_prefix(r"\\?\").unwrap_or(value))
}

fn open_parent(path: &Path) -> Result<ParentHandle> {
    let wide = engine::long_wide(path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    ensure!(
        handle != INVALID_HANDLE_VALUE,
        "无法只读打开元数据父目录：{}",
        std::io::Error::last_os_error()
    );
    Ok(ParentHandle(handle))
}

fn parent_identity(handle: HANDLE, expected_path: &Path) -> Result<ParentIdentity> {
    let mut basic = BY_HANDLE_FILE_INFORMATION::default();
    ensure!(
        unsafe { GetFileInformationByHandle(handle, &mut basic) } != 0,
        "无法读取父目录身份：{}",
        std::io::Error::last_os_error()
    );
    ensure!(
        basic.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0
            && basic.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "元数据父目录不是普通目录"
    );
    let mut filesystem = [0u16; 32];
    ensure!(
        unsafe {
            GetVolumeInformationByHandleW(
                handle,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                filesystem.as_mut_ptr(),
                filesystem.len() as u32,
            )
        } != 0,
        "无法确认父目录文件系统：{}",
        std::io::Error::last_os_error()
    );
    let fs_len = filesystem
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(filesystem.len());
    ensure!(
        String::from_utf16(&filesystem[..fs_len])? == "NTFS",
        "元数据回退仅支持 NTFS"
    );
    let mut id = FILE_ID_INFO::default();
    ensure!(
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                &mut id as *mut _ as _,
                size_of::<FILE_ID_INFO>() as u32,
            )
        } != 0,
        "无法取得父目录完整卷身份：{}",
        std::io::Error::last_os_error()
    );
    ensure!(
        id.FileId.Identifier[8..].iter().all(|value| *value == 0),
        "父目录不是64位 NTFS 引用"
    );
    let reference = u64::from_le_bytes(id.FileId.Identifier[..8].try_into()?);
    ensure!(
        reference == ((u64::from(basic.nFileIndexHigh) << 32) | u64::from(basic.nFileIndexLow)),
        "父目录引用不一致"
    );
    ensure!(
        reference >> 48 != 0 && ((reference & RECORD_MASK) >= 16 || reference & RECORD_MASK == 5),
        "父目录引用属于不支持的保留记录"
    );
    let mut final_path = vec![0u16; 32_768];
    let length = unsafe {
        GetFinalPathNameByHandleW(handle, final_path.as_mut_ptr(), final_path.len() as u32, 0)
    } as usize;
    ensure!(
        length > 0 && length < final_path.len(),
        "无法确认父目录实际路径：{}",
        std::io::Error::last_os_error()
    );
    let actual_path = String::from_utf16(&final_path[..length])?;
    let expected_path = expected_path
        .to_str()
        .context("元数据父路径包含无效 Unicode")?;
    ensure!(
        path_identity(&actual_path) == path_identity(expected_path),
        "父目录路径已重定向或改变"
    );
    Ok(ParentIdentity {
        volume_serial: id.VolumeSerialNumber,
        reference,
    })
}

fn find_leaf(handle: HANDLE, requested: &str) -> Result<Leaf> {
    let requested_key = engine::path_key(requested);
    // u64 storage satisfies FILE_ID_BOTH_DIR_INFO's required 8-byte alignment.
    let mut storage = vec![0u64; DIRECTORY_BYTES / 8];
    let mut folded = None;
    let mut folded_count = 0usize;
    let mut seen = 0usize;
    for page in 0..MAX_DIRECTORY_PAGES {
        storage.fill(0);
        let class = if page == 0 {
            FileIdBothDirectoryRestartInfo
        } else {
            FileIdBothDirectoryInfo
        };
        if unsafe {
            GetFileInformationByHandleEx(
                handle,
                class,
                storage.as_mut_ptr().cast(),
                DIRECTORY_BYTES as u32,
            )
        } == 0
        {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                ensure!(folded_count == 1, "元数据叶名缺失或大小写身份不唯一");
                return folded.context("元数据叶名缺失");
            }
            return Err(error.into());
        }
        // All bytes were initialized above, and the kernel owns no reference
        // after the synchronous query returns. Parse fields using checked reads.
        let bytes =
            unsafe { std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), DIRECTORY_BYTES) };
        let mut offset = 0usize;
        loop {
            seen += 1;
            ensure!(
                seen <= MAX_DIRECTORY_ENTRIES,
                "父目录超过元数据回退的枚举边界"
            );
            let next = read_u32(bytes, offset)? as usize;
            let remaining = if next == 0 {
                DIRECTORY_BYTES - offset
            } else {
                next
            };
            let end = offset.checked_add(remaining).context("目录项边界溢出")?;
            ensure!(end <= DIRECTORY_BYTES && remaining >= 104, "目录项长度无效");
            let item = &bytes[offset..end];
            let length = read_u32(
                item,
                std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength),
            )? as usize;
            ensure!(
                length > 0 && length.is_multiple_of(2) && length <= 510,
                "目录叶名长度无效"
            );
            let raw = item
                .get(
                    std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName)
                        ..std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName) + length,
                )
                .context("目录叶名越界")?;
            let units: Vec<_> = raw
                .chunks_exact(2)
                .map(|value| u16::from_le_bytes([value[0], value[1]]))
                .collect();
            let name = String::from_utf16(&units)?;
            if engine::path_key(&name) == requested_key {
                let attrs = read_u32(
                    item,
                    std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileAttributes),
                )?;
                ensure!(
                    attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0,
                    "元数据回退不接受目录或重解析点"
                );
                let leaf = Leaf {
                    name,
                    reference: read_u64(item, std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileId))?,
                };
                ensure!(
                    leaf.reference >> 48 != 0 && leaf.reference & RECORD_MASK >= 16,
                    "文件引用无效或保留"
                );
                folded_count += 1;
                folded = Some(leaf);
            }
            if next == 0 {
                break;
            }
            ensure!(
                next.is_multiple_of(8)
                    && next >= std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName)
                    && end > offset,
                "目录项链偏移无效"
            );
            offset = end;
        }
    }
    bail!("父目录超过元数据回退的分页边界")
}

pub(super) fn metadata(path: &Path) -> Result<ExactRecordMetadata> {
    ensure!(path.is_absolute(), "元数据路径不是绝对路径");
    let letter = drive_letter(path).context("元数据回退只支持带盘符的本地路径")?;
    let parent_path = path.parent().context("元数据路径没有父目录")?;
    let requested_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .context("元数据叶名无效")?;
    ensure!(
        !requested_name.contains([':', '\0', '/', '\\']),
        "元数据叶名包含不支持的字符"
    );
    let parent = open_parent(parent_path)?;
    let identity = parent_identity(parent.0, parent_path)?;
    let leaf = find_leaf(parent.0, requested_name)?;
    let mut volume = Volume::open(letter)?;
    let volume_info = volume.control(FSCTL_GET_NTFS_VOLUME_DATA, &[], 128)?;
    ensure!(
        read_u16(&volume_info, 100)? == 3 && read_u16(&volume_info, 102)? == 1,
        "精确记录回退只接受 NTFS 3.1"
    );
    verify_volume_serial(identity.volume_serial, &volume_info)?;
    let response = volume.control(
        FSCTL_GET_NTFS_FILE_RECORD,
        &leaf.reference.to_le_bytes(),
        volume.record + 16,
    )?;
    let metadata = decode_record(
        &mut volume,
        &response,
        leaf.reference,
        identity.reference,
        &leaf.name,
        identity.volume_serial,
    )?;
    // Reopen the requested parent so replacement of that namespace cannot be
    // hidden by the first, still-valid handle. Recheck the leaf after the IOCTL.
    let current_parent = open_parent(parent_path)?;
    ensure!(
        parent_identity(current_parent.0, parent_path)? == identity,
        "元数据父目录在读取期间改变"
    );
    ensure!(
        find_leaf(current_parent.0, requested_name)? == leaf,
        "元数据叶名或引用在读取期间改变"
    );
    Ok(metadata)
}

pub(super) fn verify_volume_serial(expected: u64, volume_info: &[u8]) -> Result<()> {
    ensure!(
        read_u64(volume_info, 0)? == expected,
        "父目录与原始卷身份不一致"
    );
    Ok(())
}

pub(super) fn decode_record(
    volume: &mut Volume,
    response: &[u8],
    expected: u64,
    parent: u64,
    name: &str,
    volume_serial: u64,
) -> Result<ExactRecordMetadata> {
    ensure!(
        expected >> 48 != 0
            && expected & RECORD_MASK >= 16
            && parent >> 48 != 0
            && public_file_reference(parent),
        "NTFS 请求引用无效或保留"
    );
    let returned = read_u64(response, 0)?;
    ensure!(
        returned & RECORD_MASK == expected & RECORD_MASK
            && (returned >> 48 == 0 || returned == expected),
        "NTFS 控制返回了其他记录"
    );
    let length = read_u32(response, 8)? as usize;
    ensure!(length == volume.record, "NTFS 控制记录长度不符");
    let bytes = response
        .get(12..12 + length)
        .context("NTFS 控制记录不完整")?;
    ensure!(bytes.get(..4) == Some(b"FILE"), "NTFS 控制记录签名无效");
    ensure!(
        (returned & RECORD_MASK) | (u64::from(read_u16(bytes, 16)?) << 48) == expected,
        "NTFS 控制记录序列已改变"
    );
    ensure!(
        read_u32(bytes, 44)? == (expected & RECORD_MASK) as u32,
        "NTFS 控制记录头的记录号不符"
    );
    let flags = read_u16(bytes, 22)?;
    ensure!(
        flags == 1 && read_u64(bytes, 32)? == 0,
        "NTFS 回退需要启用的普通文件主记录"
    );
    let first = read_u16(bytes, 20)? as usize;
    let used = read_u32(bytes, 24)? as usize;
    ensure!(
        read_u32(bytes, 28)? as usize == length && used <= length && first >= 42 && first <= used,
        "NTFS 控制属性区域无效"
    );
    let usa = read_u16(bytes, 4)? as usize;
    let usa_count = read_u16(bytes, 6)? as usize;
    ensure!(
        volume.sector >= 512
            && length.is_multiple_of(volume.sector)
            && usa_count == length / volume.sector + 1
            && usa >= 8
            && usa + usa_count * 2 <= first,
        "NTFS 控制 USA 边界无效"
    );
    for sector in 1..usa_count {
        ensure!(
            read_u16(bytes, sector * volume.sector - 2)? == read_u16(bytes, usa + sector * 2)?,
            "NTFS 控制记录不是已验证的 fixed USA 格式"
        );
    }
    let mut offset = first;
    let mut filename_count = 0u16;
    let mut non_dos_count = 0usize;
    let mut dos_parents = Vec::new();
    let mut si_count = 0;
    let mut data_count = 0;
    let mut ended = false;
    while offset + 4 <= used {
        let kind = read_u32(bytes, offset)?;
        if kind == u32::MAX {
            ended = true;
            break;
        }
        let size = read_u32(bytes, offset + 4)? as usize;
        ensure!(
            size >= 24 && size.is_multiple_of(8) && size <= used - offset,
            "NTFS 控制属性越界"
        );
        let attr = &bytes[offset..offset + size];
        ensure!(attr[8] <= 1, "NTFS 控制属性格式无效");
        match kind {
            0x20 => bail!("NTFS 主记录包含属性列表，保留原读取错误"),
            0x10 => {
                ensure!(attr[9] == 0, "NTFS 标准信息不应有属性名");
                si_count += 1;
            }
            0x80 if attr[9] == 0 => {
                data_count += 1;
                ensure!(
                    attr[8] == 0 || read_u64(attr, 16)? == 0,
                    "NTFS 数据首区间缺失"
                );
            }
            0x30 => {
                ensure!(attr[9] == 0, "NTFS 文件名不应有属性名");
                ensure!(attr[8] == 0, "NTFS 文件名不是驻留属性");
                let value = resident_value(attr)?;
                let units = usize::from(*value.get(64).context("NTFS 文件名长度缺失")?);
                let ns = *value.get(65).context("NTFS 文件名空间缺失")?;
                ensure!(ns <= 3 && units > 0, "NTFS 文件名空间无效");
                let raw = value.get(66..66 + units * 2).context("NTFS 文件名不完整")?;
                let decoded = String::from_utf16(
                    &raw.chunks_exact(2)
                        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                        .collect::<Vec<_>>(),
                )?;
                ensure!(
                    !decoded.contains(['\0', '/', '\\']) && decoded != "." && decoded != "..",
                    "NTFS 文件名无效"
                );
                filename_count = filename_count
                    .checked_add(1)
                    .context("NTFS 文件名计数溢出")?;
                if ns == 2 {
                    dos_parents.push(read_u64(value, 0)?);
                } else {
                    non_dos_count += 1;
                }
            }
            _ => {}
        }
        offset += size;
    }
    ensure!(
        ended
            && si_count == 1
            && data_count == 1
            && filename_count > 0
            && read_u16(bytes, 18)? == filename_count,
        "NTFS 主记录的元数据或文件名不完整"
    );
    let mut arena = Vec::new();
    let mut links = Vec::new();
    let record = parse_fixed_record(
        volume,
        bytes,
        expected & RECORD_MASK,
        false,
        Some(NameSink {
            arena: &mut arena,
            links: &mut links,
        }),
    )?
    .context("NTFS 控制记录未启用")?;
    ensure!(
        record.reference == expected && record.base == 0 && record.references.is_empty(),
        "NTFS 主记录身份不一致"
    );
    ensure!(
        links.len() == non_dos_count && !links.is_empty(),
        "NTFS 非DOS重复名的链接语义未证明"
    );
    ensure!(
        dos_parents.iter().all(|parent| links
            .iter()
            .any(|link| link.parent == *parent && matches!(link.namespace, 1 | 3))),
        "NTFS DOS别名缺少可验证的Win32父项"
    );
    ensure!(
        links.iter().any(|link| link.parent == parent
            && arena.get(link.start as usize..link.start as usize + link.length as usize)
                == Some(name.as_bytes())),
        "NTFS 主记录不再包含所请求的父目录和叶名"
    );
    let attributes = record.attributes.context("NTFS 标准属性缺失")?;
    ensure!(
        attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0,
        "NTFS 回退不接受目录或重解析点"
    );
    let modified = record.modified.context("NTFS 标准修改时间缺失")?;
    let size = record.size.context("NTFS 未命名数据大小缺失")?;
    ensure!(size <= i64::MAX as u64, "NTFS 文件大小无效");
    let logical_links = u32::try_from(links.len())?;
    Ok(ExactRecordMetadata {
        name: name.to_owned(),
        attributes,
        size,
        modified,
        links: logical_links,
        proof: ExactRecordProof {
            volume_serial,
            file_reference: expected,
            parent_reference: parent,
            returned_ordinal: returned & RECORD_MASK,
            raw_filename_attributes: filename_count,
            logical_links,
        },
    })
}
