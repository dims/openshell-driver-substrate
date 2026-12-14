// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The root phase of the sandbox container. The container starts as uid 0
//! with CHOWN, DAC_OVERRIDE, SETGID, SETPCAP and SETUID, for five things
//! that an unchanged image needs: the resolver file in `/etc`, a directory
//! for the agent's files in a tmpfs, a directory that the child fills for the
//! workload, a working directory for the workload of an image that names
//! none, and the drop to the workload's identity. DAC_OVERRIDE is for an
//! image whose `/etc`, `/run` or `/` belongs to another user than root.
//!
//! The phase reads its arguments and the directory that the container starts
//! in: it ends before the agent takes any input from the network. It changes
//! the owner of three directories at most, not of a tree and not of what is
//! behind a link. It runs before the agent starts a thread, because the capability
//! calls change one thread.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// What the phase does. Every value comes from the agent's arguments.
#[derive(Debug, PartialEq)]
pub struct RootPhase {
    /// The resolver file of the container, and the one address it names
    /// after the phase.
    pub resolver: PathBuf,
    pub nameserver: String,
    /// The workload's identity, which is not root.
    pub uid: u32,
    pub gid: u32,
    /// The directory of the agent's files. The phase makes it for the
    /// workload's identity only, in a tmpfs that is not the file system of
    /// `/`: a snapshot of the root file system has no file of it.
    pub private: PathBuf,
    /// A directory of the workload's identity that each user can read.
    pub public: PathBuf,
    /// The workload's working directory in an image that names none. The
    /// phase makes it.
    pub workdir: PathBuf,
}

/// What the phase leaves to the agent.
#[derive(Debug)]
pub struct Prepared {
    /// The workload's working directory. The process is in it.
    pub workdir: String,
    /// The directory of the agent's files, open. The agent names each file
    /// by it and not by a path, which another process of the workload's
    /// identity can give to another directory.
    pub private: OwnedFd,
}

/// Why the phase did not end.
#[derive(Debug)]
pub enum Failure {
    /// The container started as this user and not as root, so the process
    /// has nothing to drop. The template asks for uid 0 (`run_as_user`). A
    /// Substrate that does not know the field starts a container as the
    /// `USER` of its image, and gives another user than root no capability.
    NotRoot(u32),
    /// A step failed, and the process is the workload's identity.
    Dropped(io::Error),
    /// The drop failed: the process is root.
    AsRoot(io::Error),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRoot(uid) => write!(
                f,
                "the container starts as uid {uid}: Substrate did not apply the template's run_as_user"
            ),
            Self::Dropped(e) | Self::AsRoot(e) => write!(f, "the root phase: {e}"),
        }
    }
}

impl RootPhase {
    /// Point the resolver file at the nameserver, give the directories to
    /// the workload's identity, become that identity with no capability and
    /// with `no_new_privs`, and enter the workload's working directory.
    pub fn run(&self) -> Result<Prepared, Failure> {
        // SAFETY: geteuid reads one value of the process.
        let euid = unsafe { libc::geteuid() };
        if euid != 0 {
            return Err(Failure::NotRoot(euid));
        }
        let prepared = std::env::current_dir().and_then(|start| self.prepare(start));
        let dropped = drop_to(self.uid, self.gid);
        ended(prepared, dropped, |prepared| {
            let workdir = Path::new(&prepared.workdir);
            std::env::set_current_dir(workdir).map_err(|e| at(workdir, e))
        })
    }

    /// The steps that need root, in a container that starts in `start`: the
    /// `WORKDIR` of its image.
    fn prepare(&self, start: PathBuf) -> io::Result<Prepared> {
        write_resolver(&self.resolver, &self.nameserver)?;
        let root = Path::new("/");
        let root = fs::metadata(root).map_err(|e| at(root, e))?.dev();
        let private = private_dir(&self.private, self.uid, self.gid, root)?;
        own_dir(&self.public, 0o755, self.uid, self.gid)?;
        Ok(Prepared {
            workdir: self.working_dir(start)?,
            private,
        })
    }

    /// The workload's working directory in a container that starts in
    /// `start`. The one of an image stays as the image has it.
    fn working_dir(&self, start: PathBuf) -> io::Result<String> {
        // An image with no `WORKDIR` starts in `/`.
        let workdir = if start == Path::new("/") || start == self.workdir {
            own_dir(&self.workdir, 0o755, self.uid, self.gid)?;
            self.workdir.clone()
        } else {
            start
        };
        workdir.into_os_string().into_string().map_err(|dir| {
            io::Error::other(format!(
                "the working directory {} is not UTF-8",
                dir.to_string_lossy()
            ))
        })
    }
}

/// The result of the phase from its steps: `prepared` as root, `dropped`,
/// and `enter` as the workload's identity with what the steps made. The drop
/// runs after a failed step too, so the process can say what failed to the
/// driver.
fn ended<T>(
    prepared: io::Result<T>,
    dropped: io::Result<()>,
    enter: impl FnOnce(&T) -> io::Result<()>,
) -> Result<T, Failure> {
    if let Err(e) = dropped {
        return Err(Failure::AsRoot(match prepared {
            Ok(_) => e,
            Err(first) => io::Error::other(format!("{first}; then the drop: {e}")),
        }));
    }
    prepared
        .and_then(|made| enter(&made).map(|()| made))
        .map_err(Failure::Dropped)
}

/// `e` with the path of the step that failed.
fn at(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// A new file takes the place of `resolver`, so a link there is replaced
/// and not followed.
fn write_resolver(resolver: &Path, nameserver: &str) -> io::Result<()> {
    let mut new = OsString::from(resolver);
    new.push(".openshell");
    let new = PathBuf::from(new);
    match fs::remove_file(&new) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(at(&new, e)),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&new)
        .map_err(|e| at(&new, e))?;
    writeln!(file, "nameserver {nameserver}").map_err(|e| at(&new, e))?;
    fs::rename(&new, resolver).map_err(|e| at(resolver, e))
}

/// `dir` exists as a directory of `uid:gid`. A new one gets `mode`; one that
/// is there keeps its mode, and what is in it keeps its owner.
fn own_dir(dir: &Path, mode: u32, uid: u32, gid: u32) -> io::Result<()> {
    match DirBuilder::new().mode(mode).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(at(dir, e)),
    }
    if !fs::symlink_metadata(dir).map_err(|e| at(dir, e))?.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    std::os::unix::fs::lchown(dir, Some(uid), Some(gid)).map_err(|e| at(dir, e))
}

/// A new directory `dir` of `uid:gid`, for that user only, open. Its parent
/// is there, with no link at its name, and it is in a tmpfs on another
/// device than `root`, the one of `/`. The phase makes no parent, and it
/// takes no directory that is there: that one has what another process
/// left.
#[cfg(target_os = "linux")]
fn private_dir(dir: &Path, uid: u32, gid: u32, root: u64) -> io::Result<OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    const DIRECTORY: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(io::Error::other(format!("{} has no parent", dir.display())));
    };
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|e| at(dir, e.into()))?;
    let within = OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY)
        .open(parent)
        .map_err(|e| at(parent, e))?;
    // SAFETY: a statfs is integers only, and zero is one of each.
    let mut system: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: fstatfs writes one statfs, and the directory is open.
    if unsafe { libc::fstatfs(within.as_raw_fd(), &raw mut system) } != 0 {
        return Err(at(parent, io::Error::last_os_error()));
    }
    let kind = i128::from(system.f_type);
    if kind != i128::from(libc::TMPFS_MAGIC) {
        return Err(io::Error::other(format!(
            "{}: the file system is no tmpfs (type {kind:#x})",
            parent.display()
        )));
    }
    if within.metadata().map_err(|e| at(parent, e))?.dev() == root {
        return Err(io::Error::other(format!(
            "{}: the directory is in the file system of /",
            parent.display()
        )));
    }
    // SAFETY: mkdirat and openat read a C string, and the directory is open.
    if unsafe { libc::mkdirat(within.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        return Err(at(dir, io::Error::last_os_error()));
    }
    // SAFETY: as above.
    let made = unsafe { libc::openat(within.as_raw_fd(), name.as_ptr(), DIRECTORY) };
    if made < 0 {
        return Err(at(dir, io::Error::last_os_error()));
    }
    // SAFETY: a new descriptor, which nothing else has.
    let made = unsafe { OwnedFd::from_raw_fd(made) };
    // The directory that is open, and not what its name is now.
    std::os::unix::fs::fchown(&made, Some(uid), Some(gid)).map_err(|e| at(dir, e))?;
    Ok(made)
}

#[cfg(not(target_os = "linux"))]
fn private_dir(_dir: &Path, _uid: u32, _gid: u32, _root: u64) -> io::Result<OwnedFd> {
    Err(io::Error::other("the private directory needs Linux"))
}

/// The sequence of `enter_capability_free_identity` in openshell-sandbox:
/// the bounding set first, while the process may still change it.
#[cfg(target_os = "linux")]
fn drop_to(uid: u32, gid: u32) -> io::Result<()> {
    const NONE: libc::c_ulong = 0;
    fn check(result: libc::c_long) -> io::Result<()> {
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    // capset(2), version 3: two words for each set.
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    struct Sets {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    let last: libc::c_ulong = fs::read_to_string("/proc/sys/kernel/cap_last_cap")?
        .trim()
        .parse()
        .map_err(io::Error::other)?;
    for capability in 0..=last {
        // SAFETY: prctl with integer arguments only.
        check(unsafe { libc::prctl(libc::PR_CAPBSET_DROP, capability, NONE, NONE, NONE) }.into())?;
    }
    // SAFETY: an empty group list; then the three ids of the process, so it
    // cannot take root back.
    check(unsafe { libc::setgroups(0, std::ptr::null()) }.into())?;
    check(unsafe { libc::setresgid(gid, gid, gid) }.into())?;
    check(unsafe { libc::setresuid(uid, uid, uid) }.into())?;
    let mut header = Header {
        version: 0x2008_0522,
        pid: 0,
    };
    let empty = [const {
        Sets {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        }
    }; 2];
    // SAFETY: capset reads the header and the two words of each set.
    check(unsafe { libc::syscall(libc::SYS_capset, &raw mut header, empty.as_ptr()) })?;
    // SAFETY: prctl with integer arguments only.
    check(
        unsafe {
            libc::prctl(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
                NONE,
                NONE,
                NONE,
            )
        }
        .into(),
    )?;
    check(
        unsafe {
            libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                NONE,
                NONE,
                NONE,
            )
        }
        .into(),
    )
}

#[cfg(not(target_os = "linux"))]
fn drop_to(_uid: u32, _gid: u32) -> io::Result<()> {
    Err(io::Error::other("the drop needs Linux"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn the_resolver_file_replaces_a_link_and_leaves_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, "nameserver 169.254.17.1\n").unwrap();
        let resolver = dir.path().join("resolv.conf");
        std::os::unix::fs::symlink(&target, &resolver).unwrap();
        // What a first run left when it ended between the two steps.
        fs::write(dir.path().join("resolv.conf.openshell"), "old").unwrap();

        write_resolver(&resolver, "127.0.0.53").unwrap();

        assert!(fs::symlink_metadata(&resolver).unwrap().is_file());
        assert_eq!(
            fs::read_to_string(&resolver).unwrap(),
            "nameserver 127.0.0.53\n"
        );
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "nameserver 169.254.17.1\n"
        );
        assert!(!dir.path().join("resolv.conf.openshell").exists());
    }

    #[test]
    fn a_directory_is_made_or_kept_and_a_link_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let owner = fs::metadata(dir.path()).unwrap();
        let (uid, gid) = (owner.uid(), owner.gid());

        let made = dir.path().join("sandbox");
        own_dir(&made, 0o700, uid, gid).unwrap();
        assert_eq!(fs::metadata(&made).unwrap().mode() & 0o777, 0o700);
        fs::write(made.join("kept"), "x").unwrap();
        fs::set_permissions(&made, fs::Permissions::from_mode(0o750)).unwrap();
        own_dir(&made, 0o700, uid, gid).unwrap();
        assert!(made.join("kept").exists());
        assert_eq!(fs::metadata(&made).unwrap().mode() & 0o777, 0o750);

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&made, &link).unwrap();
        own_dir(&link, 0o700, uid, gid).unwrap_err();
        own_dir(&made.join("kept"), 0o700, uid, gid).unwrap_err();
    }

    #[test]
    fn the_working_directory_is_the_one_of_the_image_or_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let owner = fs::metadata(dir.path()).unwrap();
        let phase = RootPhase {
            resolver: dir.path().join("resolv.conf"),
            nameserver: "127.0.0.53".to_string(),
            uid: owner.uid(),
            gid: owner.gid(),
            private: dir.path().join("private"),
            public: dir.path().join("public"),
            workdir: dir.path().join("sandbox"),
        };
        let fallback = phase.workdir.to_str().unwrap();

        // The container starts in the `WORKDIR` of its image.
        let image = dir.path().join("app");
        fs::create_dir(&image).unwrap();
        fs::set_permissions(&image, fs::Permissions::from_mode(0o750)).unwrap();
        assert_eq!(
            phase.working_dir(image.clone()).unwrap(),
            image.to_str().unwrap()
        );
        assert_eq!(fs::metadata(&image).unwrap().mode() & 0o777, 0o750);
        assert!(!phase.workdir.exists());

        // An image with none starts in `/`.
        assert_eq!(phase.working_dir("/".into()).unwrap(), fallback);
        assert_eq!(fs::metadata(&phase.workdir).unwrap().mode() & 0o777, 0o755);
        assert_eq!(phase.working_dir(phase.workdir.clone()).unwrap(), fallback);
    }

    /// A directory in the tmpfs that each Linux has at `/dev/shm`, the user
    /// and the group of the test process, and the device of `/`. The test
    /// process is not root: it gives a directory to no other user.
    #[cfg(target_os = "linux")]
    fn shm() -> (tempfile::TempDir, u32, u32, u64) {
        let shm = tempfile::tempdir_in("/dev/shm").unwrap();
        let owner = fs::metadata(shm.path()).unwrap();
        let root = fs::metadata("/").unwrap().dev();
        (shm, owner.uid(), owner.gid(), root)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_private_directory_is_a_new_one_of_its_owner_only_and_open() {
        use std::os::fd::AsRawFd;

        let (shm, uid, gid, root) = shm();
        let dir = shm.path().join("private");
        let made = private_dir(&dir, uid, gid, root).unwrap();
        let now = fs::symlink_metadata(&dir).unwrap();
        assert!(now.is_dir());
        assert_eq!(now.mode() & 0o7777, 0o700);
        assert_eq!((now.uid(), now.gid()), (uid, gid));
        // The child of the agent does not get the directory.
        // SAFETY: fcntl reads the flags of a descriptor.
        let flags = unsafe { libc::fcntl(made.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        let held = fs::File::from(made).metadata().unwrap();
        assert_eq!((held.dev(), held.ino()), (now.dev(), now.ino()));

        // The owner is the one that the phase names.
        let other = shm.path().join("other");
        let refused = private_dir(&other, uid + 1, gid, root).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        let text = refused.to_string();
        assert!(
            text.starts_with(&format!("{}: ", other.display())),
            "{text}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_private_directory_has_a_parent_in_a_tmpfs_that_is_not_the_file_system_of_the_root() {
        let (shm, uid, gid, root) = shm();
        let parent = shm.path().display();
        let refused = |dir: &Path, root| private_dir(dir, uid, gid, root).unwrap_err();

        // The file system of the processes: each Linux has it, and it is no
        // tmpfs.
        assert_eq!(
            refused(Path::new("/proc/private"), root).to_string(),
            "/proc: the file system is no tmpfs (type 0x9fa0)"
        );

        // A tmpfs that is the file system of `/`.
        let device = fs::metadata(shm.path()).unwrap().dev();
        assert_eq!(
            refused(&shm.path().join("private"), device).to_string(),
            format!("{parent}: the directory is in the file system of /")
        );

        // A link to a directory of the tmpfs.
        let (real, link) = (shm.path().join("real"), shm.path().join("link"));
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let text = refused(&link.join("private"), root).to_string();
        assert!(text.starts_with(&format!("{}: ", link.display())), "{text}");
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);

        // The phase makes no parent.
        let none = shm.path().join("none");
        let error = refused(&none.join("private"), root);
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let text = error.to_string();
        assert!(text.starts_with(&format!("{}: ", none.display())), "{text}");
        assert!(!none.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_private_directory_that_is_there_is_refused() {
        let (shm, uid, gid, root) = shm();
        let target = shm.path().join("target");
        fs::create_dir(&target).unwrap();
        for kind in ["a directory", "a file", "a link"] {
            let dir = shm.path().join(kind);
            match kind {
                "a directory" => fs::create_dir(&dir).unwrap(),
                "a file" => fs::write(&dir, "x").unwrap(),
                _ => std::os::unix::fs::symlink(&target, &dir).unwrap(),
            }
            let refused = private_dir(&dir, uid, gid, root).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists, "{kind}");
            let text = refused.to_string();
            assert!(text.starts_with(&format!("{}: ", dir.display())), "{text}");
        }
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    }

    #[test]
    fn a_failed_step_names_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("none");
        for error in [
            write_resolver(&missing.join("resolv.conf"), "127.0.0.53").unwrap_err(),
            own_dir(&missing.join("sandbox"), 0o700, 1000, 1000).unwrap_err(),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            let text = error.to_string();
            assert!(
                text.starts_with(&format!("{}/", missing.display())),
                "{text}"
            );
        }
    }

    #[test]
    fn a_failed_step_is_a_report_after_the_drop_and_the_end_of_a_process_that_is_root() {
        let failed = |text: &str| Err(io::Error::other(text.to_string()));
        let text = |ended: Result<(), Failure>| {
            let failure = ended.unwrap_err();
            (matches!(failure, Failure::Dropped(_)), failure.to_string())
        };
        // The directory that the steps made is the one that the process
        // enters, and the result.
        assert_eq!(
            ended(Ok("/app"), Ok(()), |made| {
                assert_eq!(*made, "/app");
                Ok(())
            })
            .unwrap(),
            "/app"
        );
        assert_eq!(
            text(ended(failed("the chown"), Ok(()), |()| panic!("entered"))),
            (true, "the root phase: the chown".to_string())
        );
        assert_eq!(
            text(ended(Ok(()), Ok(()), |()| failed("the chdir"))),
            (true, "the root phase: the chdir".to_string())
        );
        assert_eq!(
            text(ended(Ok(()), failed("setresuid"), |()| panic!("entered"))),
            (false, "the root phase: setresuid".to_string())
        );
        assert_eq!(
            text(ended(failed("the chown"), failed("setresuid"), |()| {
                panic!("entered")
            })),
            (
                false,
                "the root phase: the chown; then the drop: setresuid".to_string()
            )
        );
    }

    #[test]
    fn a_start_as_another_user_than_root_changes_nothing() {
        // SAFETY: geteuid reads one value of the process.
        let euid = unsafe { libc::geteuid() };
        // As root this test would run the phase and drop the test process.
        assert_ne!(euid, 0, "run the tests as another user than root");
        let dir = tempfile::tempdir().unwrap();
        let phase = RootPhase {
            resolver: dir.path().join("resolv.conf"),
            nameserver: "127.0.0.53".to_string(),
            uid: 1000,
            gid: 1000,
            private: dir.path().join("private"),
            public: dir.path().join("public"),
            workdir: dir.path().join("sandbox"),
        };
        let failure = phase.run().unwrap_err();
        assert!(matches!(failure, Failure::NotRoot(uid) if uid == euid));
        assert_eq!(
            failure.to_string(),
            format!(
                "the container starts as uid {euid}: Substrate did not apply the template's run_as_user"
            )
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
