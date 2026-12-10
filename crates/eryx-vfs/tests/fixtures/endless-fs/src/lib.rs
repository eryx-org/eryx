//! A filesystem guest that has gone wrong: every directory it lists goes on
//! for ever, each entry a file named with 4,096 `x`s, or 4,097 in a
//! directory opened as `long`. Any path opens a directory, and nothing else
//! works.

mod bindings {
    wit_bindgen::generate!({
        world: "guest-fs",
        path: "../../../wit-guest-fs",
        generate_all,
    });
}

use bindings::exports::eryx::guest_fs::mount;
use bindings::exports::wasi::filesystem::types::{
    self as fst, Advice, DescriptorBorrow, DescriptorFlags, DescriptorStat, DescriptorType,
    DirectoryEntry, ErrorCode, Filesize, MetadataHashValue, NewTimestamp, OpenFlags, PathFlags,
};
use bindings::wasi::io::streams::{InputStream, OutputStream};

/// How long every name is: the longest the host passes on.
const NAME: usize = 4096;

struct Dir {
    long: bool,
}

struct Endless {
    long: bool,
}

impl fst::GuestDirectoryEntryStream for Endless {
    fn read_directory_entry(&self) -> Result<Option<DirectoryEntry>, ErrorCode> {
        let len = if self.long { NAME + 1 } else { NAME };
        Ok(Some(DirectoryEntry {
            type_: DescriptorType::RegularFile,
            name: "x".repeat(len),
        }))
    }
}

fn unsupported<T>() -> Result<T, ErrorCode> {
    Err(ErrorCode::Unsupported)
}

impl fst::GuestDescriptor for Dir {
    fn read_via_stream(&self, _: Filesize) -> Result<InputStream, ErrorCode> {
        unsupported()
    }

    fn write_via_stream(&self, _: Filesize) -> Result<OutputStream, ErrorCode> {
        unsupported()
    }

    fn append_via_stream(&self) -> Result<OutputStream, ErrorCode> {
        unsupported()
    }

    fn advise(&self, _: Filesize, _: Filesize, _: Advice) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn sync_data(&self) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn get_flags(&self) -> Result<DescriptorFlags, ErrorCode> {
        Ok(DescriptorFlags::READ)
    }

    fn get_type(&self) -> Result<DescriptorType, ErrorCode> {
        Ok(DescriptorType::Directory)
    }

    fn set_size(&self, _: Filesize) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn set_times(&self, _: NewTimestamp, _: NewTimestamp) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn read(&self, _: Filesize, _: Filesize) -> Result<(Vec<u8>, bool), ErrorCode> {
        unsupported()
    }

    fn write(&self, _: Vec<u8>, _: Filesize) -> Result<Filesize, ErrorCode> {
        unsupported()
    }

    fn read_directory(&self) -> Result<fst::DirectoryEntryStream, ErrorCode> {
        Ok(fst::DirectoryEntryStream::new(Endless { long: self.long }))
    }

    fn sync(&self) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn create_directory_at(&self, _: String) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn stat(&self) -> Result<DescriptorStat, ErrorCode> {
        Ok(DescriptorStat {
            type_: DescriptorType::Directory,
            link_count: 1,
            size: 0,
            data_access_timestamp: None,
            data_modification_timestamp: None,
            status_change_timestamp: None,
        })
    }

    fn stat_at(&self, _: PathFlags, _: String) -> Result<DescriptorStat, ErrorCode> {
        self.stat()
    }

    fn set_times_at(
        &self,
        _: PathFlags,
        _: String,
        _: NewTimestamp,
        _: NewTimestamp,
    ) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn link_at(
        &self,
        _: PathFlags,
        _: String,
        _: DescriptorBorrow<'_>,
        _: String,
    ) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn open_at(
        &self,
        _: PathFlags,
        path: String,
        _: OpenFlags,
        _: DescriptorFlags,
    ) -> Result<fst::Descriptor, ErrorCode> {
        Ok(fst::Descriptor::new(Dir {
            long: path == "long",
        }))
    }

    fn readlink_at(&self, _: String) -> Result<String, ErrorCode> {
        unsupported()
    }

    fn remove_directory_at(&self, _: String) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn rename_at(&self, _: String, _: DescriptorBorrow<'_>, _: String) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn symlink_at(&self, _: String, _: String) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn unlink_file_at(&self, _: String) -> Result<(), ErrorCode> {
        unsupported()
    }

    fn is_same_object(&self, _: DescriptorBorrow<'_>) -> bool {
        false
    }

    // What wasi-libc numbers a listing's entries with.
    fn metadata_hash(&self) -> Result<MetadataHashValue, ErrorCode> {
        Ok(MetadataHashValue { lower: 1, upper: 0 })
    }

    fn metadata_hash_at(&self, _: PathFlags, _: String) -> Result<MetadataHashValue, ErrorCode> {
        self.metadata_hash()
    }
}

struct Guest;

impl fst::Guest for Guest {
    type Descriptor = Dir;
    type DirectoryEntryStream = Endless;

    fn filesystem_error_code(_: &bindings::wasi::io::error::Error) -> Option<ErrorCode> {
        None
    }
}

impl mount::Guest for Guest {
    fn mount(_: bool, _: bool, _: u64) -> Result<fst::Descriptor, String> {
        Ok(fst::Descriptor::new(Dir { long: false }))
    }

    fn unmount() -> Result<(), String> {
        Ok(())
    }

    fn append(_: DescriptorBorrow<'_>, _: Vec<u8>) -> Result<u64, ErrorCode> {
        unsupported()
    }

    fn get_usage() -> Result<mount::Usage, String> {
        Err("no usage".to_string())
    }

    fn check(_: bool) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
}

bindings::export!(Guest with_types_in bindings);
