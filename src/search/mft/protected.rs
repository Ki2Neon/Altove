//! Machine-local storage opened exclusively by the elevated MFT worker.

use std::{
    ffi::OsString,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
};

use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HLOCAL, LocalFree},
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo,
            GetFileInformationByHandleEx, OPEN_EXISTING,
        },
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    },
    core::{PCWSTR, PWSTR, w},
};

use crate::startup;

const ACL: PCWSTR = w!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
const DIRECTORY: &str = "Altove-MFT-Index-v1";

pub(super) struct Directory {
    path: PathBuf,
    _parent: OwnedHandle,
    _child: OwnedHandle,
}

impl Directory {
    pub(super) fn open() -> Option<Self> {
        // Resolve machine data through the known-folder API, independently of
        // any path supplied by the caller or inherited environment variables.
        let program_data = known_program_data()?;
        let parent = open_directory(&program_data)?;
        let path = program_data.join(DIRECTORY);
        create(&path)?;
        let child = open_directory(&path)?;
        if !expected_acl(&child) {
            return None;
        }
        // Neither directory can be redirected or renamed while these handles
        // (opened without FILE_SHARE_DELETE) retain the verified location.
        Some(Self {
            path,
            _parent: parent,
            _child: child,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

fn known_program_data() -> Option<PathBuf> {
    let pointer =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None) }.ok()?;
    let path = unsafe { OsString::from_wide(pointer.as_wide()) };
    unsafe { CoTaskMemFree(Some(pointer.0.cast())) };
    let path = PathBuf::from(path);
    path.is_absolute().then_some(path)
}

fn create(path: &Path) -> Option<()> {
    let path = wide(path);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // The security descriptor is referenced only during CreateDirectoryW.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            ACL,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
        .ok()?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let result = CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes));
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        match result {
            Ok(()) => Some(()),
            Err(error) if error.code() == ERROR_ALREADY_EXISTS.to_hresult() => Some(()),
            Err(_) => None,
        }
    }
}

fn open_directory(path: &Path) -> Option<OwnedHandle> {
    let path = wide(path);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
        .ok()?;
        let owner = OwnedHandle::from_raw_handle(handle.0);
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        GetFileInformationByHandleEx(
            handle,
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
        .ok()?;
        (tag.FileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0)
            == FILE_ATTRIBUTE_DIRECTORY.0)
            .then_some(owner)
    }
}

fn expected_acl(directory: &OwnedHandle) -> bool {
    let mask = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut encoded = PWSTR::null();
    unsafe {
        if GetSecurityInfo(
            startup::raw(directory),
            SE_FILE_OBJECT,
            mask,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        ) != ERROR_SUCCESS
        {
            return false;
        }
        let converted = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            mask,
            &mut encoded,
            None,
        );
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        if converted.is_err() {
            return false;
        }
        let matches = encoded.as_wide() == ACL.as_wide();
        let _ = LocalFree(Some(HLOCAL(encoded.0.cast())));
        matches
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}
