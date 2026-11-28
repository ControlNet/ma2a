#![allow(unsafe_code, reason = "audited Windows ACL FFI boundary")]
//! Writes and checks the private ACL through a handle that does not follow a reparse point,
//! with the Win32 security API.

use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    io,
    mem::{self, offset_of},
    os::windows::{
        ffi::OsStrExt as _,
        fs::OpenOptionsExt as _,
        io::{AsRawHandle as _, FromRawHandle as _},
    },
    path::Path,
    ptr,
};

use windows_sys::Win32::{
    Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_FLAGS, ACL, ACL_REVISION, ACL_SIZE_INFORMATION, AclSizeInformation,
        AddAccessAllowedAceEx,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo},
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetLengthSid,
        GetSecurityDescriptorControl, INHERIT_ONLY_ACE, INHERITED_ACE, InitializeAcl,
        InitializeSecurityDescriptor, IsValidAcl, IsValidSid, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, GetDriveTypeW, READ_CONTROL,
        WRITE_DAC, WRITE_OWNER,
    },
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION},
        WindowsProgramming::DRIVE_REMOTE,
    },
};

use super::windows_sid::{Sid, administrators, aligned_storage, current_user, local_system};

/// Whether the drive named by `letter` is a network share, as a mapped network drive is.
pub(super) fn is_remote_drive(letter: u8) -> bool {
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: [Category 8 - FFI boundary] `root` is a NUL-terminated UTF-16 string that outlives
    // this synchronous call.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
}

/// Opens `path`, a file or a directory, itself rather than whatever a link there points at,
/// to read its security descriptor and, when `write`, to replace its owner and DACL.
pub(super) fn open(path: &Path, write: bool) -> io::Result<File> {
    let extra = if write { WRITE_DAC | WRITE_OWNER } else { 0 };
    OpenOptions::new()
        .access_mode(READ_CONTROL | extra)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Makes the current user the owner and grants full control to the user and SYSTEM alone,
/// under a protected DACL; `inherit` carries the ACE flags a directory's children inherit by.
pub(super) fn protect(file: &File, inherit: ACE_FLAGS) -> io::Result<()> {
    let (user, mut storage) = private_acl(inherit)?;
    apply_owner_and_dacl(file, &user, storage.as_mut_ptr().cast::<ACL>())
}

/// Creates a new regular file at `path` atomically under a protected current-user-and-SYSTEM
/// DACL so it never exists on disk with inherited permissions.
pub(super) fn create_private_file(path: &Path) -> io::Result<File> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    wide.push(0);
    let (_user, mut storage) = private_acl(0)?;
    let acl = storage.as_mut_ptr().cast::<ACL>();
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let sd = ptr::from_mut(&mut descriptor).cast::<c_void>();
    // SAFETY: [Category 8 - FFI boundary] `sd` points to writable SECURITY_DESCRIPTOR storage.
    check_bool(unsafe { InitializeSecurityDescriptor(sd, SECURITY_DESCRIPTOR_REVISION) })?;
    // SAFETY: [Category 8 - FFI boundary] `sd` is initialized and `acl` outlives CreateFileW.
    check_bool(unsafe { SetSecurityDescriptorDacl(sd, 1, acl, 0) })?;
    // SAFETY: [Category 8 - FFI boundary] `sd` is initialized; SE_DACL_PROTECTED blocks inheritance.
    check_bool(unsafe { SetSecurityDescriptorControl(sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) })?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    // SAFETY: [Category 8 - FFI boundary] `wide` is NUL-terminated UTF-16 and `attributes` points
    // to the live initialized security descriptor and ACL above.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE | READ_CONTROL,
            0,
            &raw const attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: [Category 8 - FFI boundary] `handle` is an owned handle returned by CreateFileW.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Replaces the owner and the DACL with a protected list of Allow `rules`, each an access mask,
/// the ACE flags its inheritance is set by, and the account it is granted to.
#[cfg(test)]
pub(super) fn set_owner_and_dacl(
    file: &File,
    owner: &Sid,
    rules: &[(u32, ACE_FLAGS, &Sid)],
) -> io::Result<()> {
    let mut storage = build_acl(rules)?;
    apply_owner_and_dacl(file, owner, storage.as_mut_ptr().cast::<ACL>())
}

fn apply_owner_and_dacl(file: &File, owner: &Sid, acl: *mut ACL) -> io::Result<()> {
    let information = OWNER_SECURITY_INFORMATION
        | DACL_SECURITY_INFORMATION
        | PROTECTED_DACL_SECURITY_INFORMATION;
    // SAFETY: [Category 8 - FFI boundary] `file` was opened with WRITE_OWNER and WRITE_DAC;
    // `owner` and `acl` are valid and live for this synchronous call.
    let status = unsafe {
        SetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            information,
            owner.as_ptr(),
            ptr::null_mut(),
            acl,
            ptr::null(),
        )
    };
    status_result(status)
}

fn private_acl(inherit: ACE_FLAGS) -> io::Result<(Sid, Vec<usize>)> {
    let (user, system) = (current_user()?, local_system()?);
    let rules = [
        (FILE_ALL_ACCESS, inherit, &user),
        (FILE_ALL_ACCESS, inherit, &system),
    ];
    // Running as SYSTEM, the two are one account, granted once.
    let count = if user.is(system.as_ptr()) { 1 } else { 2 };
    let storage = build_acl(rules.get(..count).unwrap_or_default())?;
    Ok((user, storage))
}

fn build_acl(rules: &[(u32, ACE_FLAGS, &Sid)]) -> io::Result<Vec<usize>> {
    let ace_base = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
    let size = rules
        .iter()
        .fold(mem::size_of::<ACL>(), |size, (_, _, sid)| {
            size + ace_base + usize::try_from(sid.len()).unwrap_or(usize::MAX)
        });
    let size = u32::try_from(size).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut storage = aligned_storage(size);
    let acl = storage.as_mut_ptr().cast::<ACL>();
    // SAFETY: [Categories 8 and 10 - FFI boundary/out-of-bounds] `acl` points at `size` writable,
    // aligned bytes, the size of an ACL header plus every ACE added below.
    check_bool(unsafe { InitializeAcl(acl, size, ACL_REVISION) })?;
    for (mask, inherit, sid) in rules {
        // SAFETY: [Category 8 - FFI boundary] `acl` was initialized above with room for this ACE
        // and `sid` is a valid live SID.
        check_bool(unsafe {
            AddAccessAllowedAceEx(acl, ACL_REVISION, *inherit, *mask, sid.as_ptr())
        })?;
    }
    Ok(storage)
}

/// Whether the object `file` refers to is private: owned by the current user, SYSTEM, or the
/// Administrators group, under a protected DACL of one or two explicit Allow rules, each granting
/// every `FullControl` right over the object itself to the current user or SYSTEM and together
/// covering both (one principal when running as SYSTEM), with no inherited rule. Any other owner could rewrite the
/// DACL; Administrators can take ownership anyway, and elevated sessions may make it the default
/// owner of new objects.
pub(super) fn is_private(file: &File) -> io::Result<bool> {
    let (user, system, admins) = (current_user()?, local_system()?, administrators()?);
    let descriptor = Descriptor::read(file)?;
    let mut control = 0_u16;
    let mut revision = 0_u32;
    // SAFETY: [Category 8 - FFI boundary] the descriptor is the live one GetSecurityInfo returned
    // and both outputs are writable initialized scalars.
    check_bool(unsafe {
        GetSecurityDescriptorControl(descriptor.raw, &raw mut control, &raw mut revision)
    })?;
    let (owner, dacl) = (descriptor.owner, descriptor.dacl);
    if control & SE_DACL_PROTECTED == 0 || owner.is_null() || dacl.is_null() {
        return Ok(false);
    }
    // SAFETY: [Category 8 - FFI boundary] a non-null owner points into the live descriptor.
    if unsafe { IsValidSid(owner) } == 0 {
        return Ok(false);
    }
    Ok([&user, &system, &admins].iter().any(|sid| sid.is(owner))
        && grants_only(dacl, &user, &system))
}

/// Whether `dacl` holds one or two explicit Allow rules granting full control, which name only
/// the user or SYSTEM and together cover both.
fn grants_only(dacl: *mut ACL, user: &Sid, system: &Sid) -> bool {
    let mut info = ACL_SIZE_INFORMATION::default();
    let info_size = u32::try_from(mem::size_of::<ACL_SIZE_INFORMATION>()).unwrap_or(u32::MAX);
    // SAFETY: [Category 8 - FFI boundary] `dacl` points into the live descriptor.
    if unsafe { IsValidAcl(dacl) } == 0 {
        return false;
    }
    let out = ptr::from_mut(&mut info).cast::<c_void>();
    // SAFETY: [Category 8 - FFI boundary] `dacl` is a valid live ACL and `out` has the exact
    // layout and writable size required by AclSizeInformation.
    if unsafe { GetAclInformation(dacl, out, info_size, AclSizeInformation) } == 0
        || !(1..=2).contains(&info.AceCount)
    {
        return false;
    }
    let (mut user_seen, mut system_seen) = (false, false);
    for index in 0..info.AceCount {
        let Some(sid) = full_control_sid(dacl, index) else {
            return false;
        };
        let (is_user, is_system) = (user.is(sid), system.is(sid));
        if !is_user && !is_system {
            return false;
        }
        user_seen |= is_user;
        system_seen |= is_system;
    }
    user_seen && system_seen
}

/// The account an explicit Allow rule grants every `FullControl` right over the object itself
/// to, or `None` for any other rule, an inherit-only one that applies to children alone included.
fn full_control_sid(dacl: *mut ACL, index: u32) -> Option<PSID> {
    let mut raw_ace = ptr::null_mut();
    // SAFETY: [Category 8 - FFI boundary] `dacl` is valid and `index` is below its AceCount;
    // Windows writes one borrowed ACE pointer to `raw_ace`.
    if unsafe { GetAce(dacl, index, &raw mut raw_ace) } == 0 || raw_ace.is_null() {
        return None;
    }
    let ace = raw_ace.cast::<ACCESS_ALLOWED_ACE>();
    // SAFETY: [Category 8 - FFI boundary] every ACE begins with a valid ACE_HEADER in the live ACL.
    let header = unsafe { &(*ace).Header };
    let sid_offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
    let size = usize::from(header.AceSize);
    if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
        || u32::from(header.AceFlags) & (INHERITED_ACE | INHERIT_ONLY_ACE) != 0
        || size < sid_offset + 8
    {
        return None;
    }
    // SAFETY: [Category 8 - FFI boundary] the ACE type and minimum size were checked, so Mask is
    // an initialized field within the ACE.
    if unsafe { (*ace).Mask } & FILE_ALL_ACCESS != FILE_ALL_ACCESS {
        return None;
    }
    // SAFETY: [Categories 8 and 10 - FFI boundary/out-of-bounds] SidStart lies inside the checked
    // ACE, and at least the SID's eight header bytes follow it.
    let sid = unsafe { &raw mut (*ace).SidStart }.cast::<c_void>();
    // SAFETY: [Category 8 - FFI boundary] the SID header is inside the ACE, as checked above.
    if unsafe { IsValidSid(sid) } == 0 {
        return None;
    }
    // SAFETY: [Category 8 - FFI boundary] IsValidSid established a readable SID header.
    let length = usize::try_from(unsafe { GetLengthSid(sid) });
    // The whole SID must lie inside the ACE before anything compares it.
    (sid_offset + length.ok()? <= size).then_some(sid)
}

/// A security descriptor Windows allocated with `LocalAlloc`, freed when dropped, with the owner
/// and DACL pointers into it.
struct Descriptor {
    raw: PSECURITY_DESCRIPTOR,
    owner: PSID,
    dacl: *mut ACL,
}

impl Descriptor {
    fn read(file: &File) -> io::Result<Self> {
        let (mut raw, mut owner, mut dacl) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        // SAFETY: [Category 8 - FFI boundary] the handle is live for the borrow of `file` and was
        // opened with READ_CONTROL; every out-pointer is valid or null where optional.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &raw mut owner,
                ptr::null_mut(),
                &raw mut dacl,
                ptr::null_mut(),
                &raw mut raw,
            )
        };
        status_result(status).map(|()| Self { raw, owner, dacl })
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: [Category 8 - FFI boundary] `raw` was allocated with LocalAlloc by
        // GetSecurityInfo, or is null, and is freed exactly once, after its last use.
        let _freed = unsafe { LocalFree(self.raw) };
    }
}

fn check_bool(ok: i32) -> io::Result<()> {
    (ok != 0).then_some(()).ok_or_else(io::Error::last_os_error)
}

fn status_result(status: u32) -> io::Result<()> {
    (status == 0)
        .then_some(())
        .ok_or_else(|| io::Error::from_raw_os_error(i32::try_from(status).unwrap_or(i32::MAX)))
}
