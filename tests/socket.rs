#![cfg(unix)]

use std::{
    env, fs,
    io::Read,
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt, symlink},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Fixture {
    dir: PathBuf,
    socket: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = env::temp_dir().join(uuid::Uuid::new_v4().simple().to_string());
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        fs::write(dir.join("token"), "test-token").unwrap();
        let socket = dir.join("api");
        Self { dir, socket }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_octoconv-search"));
        cmd.env("SEARCH_SOCKET", &self.socket)
            .env("SEARCH_TOKEN_FILE", self.dir.join("token"));
        cmd
    }

    fn healthy(&self) -> bool {
        let probe = self.command().arg("healthcheck").output().unwrap();
        probe.status.success()
    }

    fn start(&self) -> Server {
        let mut server = Server(self.command().spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(server.0.try_wait().unwrap().is_none(), "server exited");
            if self.healthy() {
                return server;
            }
            assert!(Instant::now() < deadline, "server did not become healthy");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn assert_bind_fails(&self) {
        let mut server = Server(self.command().stderr(Stdio::piped()).spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "server unexpectedly started");
            thread::sleep(Duration::from_millis(50));
        }
        assert!(!server.0.wait().unwrap().success());
        let mut error = String::new();
        server
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut error)
            .unwrap();
        assert!(error.contains("cannot bind SEARCH_SOCKET"), "{error}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn healthcheck_uses_private_socket_and_recovers_after_restart() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let mode = fixture.socket.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    fixture.assert_bind_fails();
    assert!(fixture.healthy());
    drop(server);
    assert!(!fixture.healthy());
    let _restarted = fixture.start();
}

#[test]
fn bind_preserves_live_listener_file_and_symlink() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    fixture.assert_bind_fails();
    UnixStream::connect(&fixture.socket).unwrap();
    drop(listener);

    let target = fixture.dir.join("stale");
    fs::rename(&fixture.socket, &target).unwrap();
    symlink(&target, &fixture.socket).unwrap();
    fixture.assert_bind_fails();
    assert_eq!(fixture.socket.read_link().unwrap(), target);

    fs::remove_file(&fixture.socket).unwrap();
    fs::write(&fixture.socket, "keep").unwrap();
    fixture.assert_bind_fails();
    assert_eq!(fs::read_to_string(&fixture.socket).unwrap(), "keep");
}

#[test]
fn startup_respects_another_process_replacing_a_stale_socket() {
    let fixture = Fixture::new();
    drop(UnixListener::bind(&fixture.socket).unwrap());
    let directory = fs::File::open(&fixture.dir).unwrap();
    directory.try_lock().unwrap();
    fixture.assert_bind_fails();
    assert!(fixture.socket.exists());
    drop(directory);
    let _server = fixture.start();
}

#[test]
fn refuses_socket_directory_writable_by_other_users() {
    let fixture = Fixture::new();
    fs::set_permissions(&fixture.dir, fs::Permissions::from_mode(0o777)).unwrap();
    fixture.assert_bind_fails();
    assert!(!fixture.socket.exists());
}
