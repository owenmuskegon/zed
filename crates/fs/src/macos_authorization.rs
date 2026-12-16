use crate::{MTime, SaveAuthorizationCanceled, SaveContent};
use anyhow::{Context as _, Result, ensure};
use parking_lot::Mutex;
use rustix::{
    io::{FdFlags, fcntl_setfd},
    net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, recvmsg},
};
use security_framework::authorization::{Authorization, AuthorizationItemSetBuilder, Flags};
use security_framework_sys::authorization::errAuthorizationCanceled;
use std::{
    collections::HashSet,
    fs::{self, File, Metadata},
    io::{self, IoSliceMut, Write as _},
    mem::MaybeUninit,
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt as _, fs::MetadataExt as _, net::UnixStream},
    },
    path::Path,
    sync::LazyLock,
};

pub(super) async fn save(
    path: &Path,
    content: SaveContent<'_>,
    expected_mtime: MTime,
) -> Result<()> {
    let path = path.to_owned();
    let file = smol::unblock(move || open_for_save(&path, expected_mtime, authorize)).await?;
    let mut file = smol::fs::File::from(file);
    let written = content.write_to(&mut file).await?;
    file.set_len(written).await?;
    Ok(())
}

fn open_for_save(
    path: &Path,
    expected_mtime: MTime,
    open: impl FnOnce(&Path) -> Result<File>,
) -> Result<File> {
    static PENDING: LazyLock<Mutex<HashSet<(u64, u64)>>> = LazyLock::new(Default::default);

    let target = fs::canonicalize(path)?;
    let before = fs::metadata(&target)?;
    ensure!(
        before.is_file(),
        "Only regular files can be saved with authorization"
    );
    ensure!(
        MTime(before.modified()?) == expected_mtime,
        "File changed on disk before authorization"
    );
    let identity = (before.dev(), before.ino());
    if !PENDING.lock().insert(identity) {
        return Err(SaveAuthorizationCanceled.into());
    }
    let _pending = util::defer(move || {
        PENDING.lock().remove(&identity);
    });

    let file = open(&target)?;
    let unchanged = |metadata: &Metadata| {
        metadata.is_file()
            && (metadata.dev(), metadata.ino()) == identity
            && metadata.len() == before.len()
            && (metadata.mtime(), metadata.mtime_nsec()) == (before.mtime(), before.mtime_nsec())
            && (metadata.ctime(), metadata.ctime_nsec()) == (before.ctime(), before.ctime_nsec())
    };
    ensure!(
        fs::canonicalize(path)? == target
            && unchanged(&fs::metadata(path)?)
            && unchanged(&file.metadata()?),
        "File changed on disk while waiting for authorization. Review the changes before saving again"
    );
    Ok(file)
}

fn authorize(target: &Path) -> Result<File> {
    let mut right = b"sys.openfile.readwrite.".to_vec();
    right.extend_from_slice(target.as_os_str().as_bytes());
    let rights = AuthorizationItemSetBuilder::new().add_right(right)?.build();
    let environment = AuthorizationItemSetBuilder::new()
        .add_string(
            "prompt",
            format!("Zed needs permission to save {target:?}."),
        )?
        .build();
    let authorization = match Authorization::new(
        Some(rights),
        Some(environment),
        Flags::INTERACTION_ALLOWED | Flags::EXTEND_RIGHTS | Flags::PREAUTHORIZE,
    ) {
        Ok(authorization) => authorization,
        Err(error) if error.code() == errAuthorizationCanceled => {
            return Err(SaveAuthorizationCanceled.into());
        }
        Err(error) => return Err(error).context("Administrator authorization failed"),
    };

    let (reader, mut writer) = io::pipe()?;
    writer.write_all(
        &authorization
            .make_external_form()?
            .bytes
            .map(|byte| byte as u8),
    )?;
    drop(writer);
    let (receiver, sender) = UnixStream::pair()?;
    // authopen -w would truncate the file before we can verify the returned descriptor.
    ensure!(
        fs::symlink_metadata(target)?.is_file(),
        "The authorized file has been replaced"
    );
    let output = smol::block_on(
        smol::process::Command::new("/usr/libexec/authopen")
            .args(["-extauth", "-stdoutpipe", "-o"])
            .arg(libc::O_RDWR.to_string())
            .arg(target)
            .stdin(reader)
            .stdout(OwnedFd::from(sender))
            .output(),
    )
    .context("Running authopen")?;
    ensure!(
        output.status.success(),
        "authopen failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    receive_file(&receiver)
}

fn receive_file(receiver: &UnixStream) -> Result<File> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut payload = [0; 1];
    let message = recvmsg(
        receiver,
        &mut [IoSliceMut::new(&mut payload)],
        &mut control,
        RecvFlags::empty(),
    )?;
    ensure!(
        !message.flags.contains(ReturnFlags::CTRUNC),
        "Truncated authopen response"
    );
    let mut messages = control.drain();
    let Some(RecvAncillaryMessage::ScmRights(mut descriptors)) = messages.next() else {
        anyhow::bail!("authopen did not return a file descriptor");
    };
    let descriptor = descriptors
        .next()
        .context("Missing authopen file descriptor")?;
    fcntl_setfd(&descriptor, FdFlags::CLOEXEC)?;
    ensure!(
        descriptors.next().is_none() && messages.next().is_none(),
        "Unexpected authopen response"
    );
    Ok(File::from(descriptor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::{
        io::fcntl_getfd,
        net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg},
    };
    use std::{
        io::IoSlice,
        os::{
            fd::AsFd as _,
            unix::fs::{PermissionsExt as _, symlink},
        },
    };

    #[test]
    fn authorized_save_verifies_descriptor_before_writing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("name with 'quotes' $() 🐈");
        let path = directory.path().join("hosts");
        fs::write(&target, "original data")?;
        symlink(&target, &path)?;
        let before = fs::metadata(&target)?;
        let expected_mtime = MTime(before.modified()?);
        let mut file = open_for_save(&path, expected_mtime, |canonical| {
            assert_eq!(canonical, fs::canonicalize(&target)?);
            let duplicate =
                open_for_save(&path, expected_mtime, |_| anyhow::bail!("duplicate prompt"));
            assert!(duplicate.is_err_and(|error| error.is::<SaveAuthorizationCanceled>()));

            let file = File::options().write(true).open(canonical)?;
            let (receiver, sender) = UnixStream::pair()?;
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let descriptors = [file.as_fd()];
            let mut control = SendAncillaryBuffer::new(&mut space);
            assert!(control.push(SendAncillaryMessage::ScmRights(&descriptors)));
            sendmsg(
                &sender,
                &[IoSlice::new(&[0])],
                &mut control,
                SendFlags::empty(),
            )?;
            receive_file(&receiver)
        })?;
        assert!(fcntl_getfd(&file)?.contains(FdFlags::CLOEXEC));
        assert_eq!(fs::read(&path)?, b"original data");
        file.write_all(b"new")?;
        file.set_len(3)?;
        assert_eq!(fs::read(&target)?, b"new");
        assert_eq!(fs::read_link(&path)?, target);
        assert_eq!(before.ino(), file.metadata()?.ino());
        assert_eq!(before.mode(), file.metadata()?.mode());
        Ok(())
    }

    #[test]
    fn authorized_save_rejects_changed_files() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("hosts");
        let target = directory.path().join("target");
        let other = directory.path().join("other");
        fs::write(&target, "original")?;
        fs::write(&other, "other")?;
        symlink(&target, &path)?;
        let expected_mtime = MTime(fs::metadata(&path)?.modified()?);
        let open = |path: &Path| Ok(File::options().write(true).open(path)?);
        assert!(open_for_save(&path, expected_mtime, |_| open(&other)).is_err());
        assert!(
            open_for_save(&path, expected_mtime, |canonical| {
                fs::remove_file(&path)?;
                symlink(&other, &path)?;
                open(canonical)
            })
            .is_err()
        );
        assert!(
            open_for_save(&target, expected_mtime, |canonical| {
                fs::write(canonical, "external change")?;
                open(canonical)
            })
            .is_err()
        );
        assert_eq!(fs::read(&target)?, b"external change");
        assert_eq!(fs::read(&other)?, b"other");
        Ok(())
    }

    #[test]
    #[ignore = "Requires a logged-in macOS administrator to approve the system prompt"]
    fn authorized_save_system_prompt() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("Zed authorization test.txt");
        let path = directory.path().join("hosts");
        fs::write(&target, "original data")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o444))?;
        symlink(&target, &path)?;
        let before = fs::metadata(&target)?;
        assert!(
            File::options()
                .write(true)
                .open(&path)
                .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        );
        smol::block_on(save(
            &path,
            SaveContent::Bytes(b"new".to_vec()),
            MTime(before.modified()?),
        ))?;
        let after = fs::metadata(&target)?;
        assert_eq!(fs::read(&target)?, b"new");
        assert_eq!(fs::read_link(&path)?, target);
        assert_eq!(
            (before.ino(), before.uid(), before.gid(), before.mode()),
            (after.ino(), after.uid(), after.gid(), after.mode())
        );
        Ok(())
    }
}
