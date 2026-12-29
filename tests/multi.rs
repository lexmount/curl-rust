#![cfg(unix)]

use std::collections::HashMap;
use std::error::Error;
use std::io::{Cursor, Read};
use std::time::Duration;

use curl::easy::{Easy, List};
use curl::multi::Multi;

macro_rules! t {
    ($e:expr) => {
        match $e {
            Ok(e) => e,
            Err(e) => panic!("{} failed with {:?}", stringify!($e), e),
        }
    };
}

use crate::server::Server;
mod server;

#[cfg(all(feature = "static-curl", any(target_os = "linux", target_os = "macos")))]
#[test]
fn try_new_recovers_after_descriptor_exhaustion() {
    use std::fs::File;
    use std::process::Command;

    const CHILD: &str = "CURL_RUST_TEST_MULTI_NOFILE";
    if std::env::var_os(CHILD).is_none() {
        // Only exhaust descriptors in the child, even under parallel cargo test.
        let output = t!(Command::new("sh")
            .args(["-c", "ulimit -n 64 && exec \"$@\"", "curl-multi"])
            .arg(t!(std::env::current_exe()))
            .args(["--exact", "try_new_recovers_after_descriptor_exhaustion"])
            .env(CHILD, "1")
            .output());
        assert!(output.status.success(), "{:?}", output);
        return;
    }

    let existing = Multi::try_new().expect("create initial multi handle");
    let mut files = Vec::new();
    loop {
        match File::open("/dev/null") {
            Ok(file) => files.push(file),
            Err(err) => {
                assert_eq!(err.raw_os_error(), Some(libc::EMFILE));
                break;
            }
        }
        assert!(files.len() < 64);
    }
    assert!(Multi::try_new().is_none());
    drop(files);
    assert!(Multi::try_new().is_some());
    assert_eq!(t!(existing.perform()), 0);
}

#[test]
fn callback_panic_is_rethrown_and_does_not_poison_later_transfers() {
    use curl::easy::{Easy2, Handler};
    use std::panic::{catch_unwind, AssertUnwindSafe};

    struct PanicOnce(bool);
    impl Handler for PanicOnce {
        fn header(&mut self, _: &[u8]) -> bool {
            if std::mem::replace(&mut self.0, false) {
                panic!("header callback panic");
            }
            true
        }
    }

    let response_server = || {
        let server = Server::new();
        server.receive("GET / HTTP/1.1\r\nHost: 127.0.0.1:$PORT\r\nAccept: */*\r\n\r\n");
        server.send("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        server
    };
    let first = response_server();
    let multi = Multi::new();
    let mut easy = Easy2::new(PanicOnce(true));
    t!(easy.url(&first.url("/")));
    t!(easy.proxy(""));
    t!(easy.timeout(Duration::from_secs(10)));
    let handle = t!(multi.add2(easy));
    let panic = catch_unwind(AssertUnwindSafe(|| {
        while t!(multi.perform()) > 0 {
            t!(multi.wait(&mut [], Duration::from_secs(1)));
        }
    }))
    .unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"header callback panic"));
    let mut easy = t!(multi.remove2(handle));
    let second = response_server();
    t!(easy.url(&second.url("/")));
    let handle = t!(multi.add2(easy));
    while t!(multi.perform()) > 0 {
        t!(multi.wait(&mut [], Duration::from_secs(1)));
    }
    let mut completed = false;
    multi.messages(|message| {
        t!(message.result_for2(&handle).unwrap());
        completed = true;
    });
    assert!(completed);
}

#[test]
fn smoke() {
    let m = Multi::new();
    let mut e = Easy::new();

    let s = Server::new();
    s.receive(
        "\
         GET / HTTP/1.1\r\n\
         Host: 127.0.0.1:$PORT\r\n\
         Accept: */*\r\n\
         \r\n",
    );
    s.send("HTTP/1.1 200 OK\r\n\r\n");

    t!(e.url(&s.url("/")));
    let _e = t!(m.add(e));
    while t!(m.perform()) > 0 {
        t!(m.wait(&mut [], Duration::from_secs(1)));
    }
}

#[test]
fn smoke2() {
    let m = Multi::new();

    let s1 = Server::new();
    s1.receive(
        "\
         GET / HTTP/1.1\r\n\
         Host: 127.0.0.1:$PORT\r\n\
         Accept: */*\r\n\
         \r\n",
    );
    s1.send("HTTP/1.1 200 OK\r\n\r\n");

    let s2 = Server::new();
    s2.receive(
        "\
         GET / HTTP/1.1\r\n\
         Host: 127.0.0.1:$PORT\r\n\
         Accept: */*\r\n\
         \r\n",
    );
    s2.send("HTTP/1.1 200 OK\r\n\r\n");

    let mut e1 = Easy::new();
    t!(e1.url(&s1.url("/")));
    let _e1 = t!(m.add(e1));
    let mut e2 = Easy::new();
    t!(e2.url(&s2.url("/")));
    let _e2 = t!(m.add(e2));

    while t!(m.perform()) > 0 {
        t!(m.wait(&mut [], Duration::from_secs(1)));
    }

    let mut done = 0;
    m.messages(|msg| {
        msg.result().unwrap().unwrap();
        done += 1;
    });
    assert_eq!(done, 2);
}

#[test]
fn upload_lots() {
    use curl::multi::{Events, Socket, SocketEvents};

    #[derive(Debug)]
    enum Message {
        Timeout(Option<Duration>),
        Wait(Socket, SocketEvents, usize),
    }

    let mut m = Multi::new();
    let poll = t!(mio::Poll::new());
    let (tx, rx) = mio_extras::channel::channel();
    let tx2 = tx.clone();
    t!(m.socket_function(move |socket, events, token| {
        t!(tx2.send(Message::Wait(socket, events, token)));
    }));
    t!(m.timer_function(move |dur| {
        t!(tx.send(Message::Timeout(dur)));
        true
    }));

    let s = Server::new();
    s.receive(&format!(
        "\
         PUT / HTTP/1.1\r\n\
         Host: 127.0.0.1:$PORT\r\n\
         Accept: */*\r\n\
         Content-Length: 131072\r\n\
         \r\n\
         {}\n",
        vec!["a"; 128 * 1024 - 1].join("")
    ));
    s.send(
        "\
         HTTP/1.1 200 OK\r\n\
         \r\n",
    );

    let mut data = vec![b'a'; 128 * 1024 - 1];
    data.push(b'\n');
    let mut data = Cursor::new(data);
    let mut list = List::new();
    t!(list.append("Expect:"));
    let mut h = Easy::new();
    t!(h.url(&s.url("/")));
    t!(h.put(true));
    t!(h.read_function(move |buf| Ok(data.read(buf).unwrap())));
    t!(h.in_filesize(128 * 1024));
    t!(h.upload(true));
    t!(h.http_headers(list));

    t!(poll.register(&rx, mio::Token(0), mio::Ready::all(), mio::PollOpt::level()));

    let e = t!(m.add(h));

    let mut next_token = 1;
    let mut token_map = HashMap::new();
    let mut cur_timeout = None;
    let mut events = mio::Events::with_capacity(128);
    let mut running = true;

    while running {
        let n = t!(poll.poll(&mut events, cur_timeout));

        if n == 0 && t!(m.timeout()) == 0 {
            running = false;
        }

        for event in events.iter() {
            while event.token() == mio::Token(0) {
                match rx.try_recv() {
                    Ok(Message::Timeout(dur)) => cur_timeout = dur,
                    Ok(Message::Wait(socket, events, token)) => {
                        let evented = mio::unix::EventedFd(&socket);
                        if events.remove() {
                            println!("REMOVE: {socket} / {token} / {events:?}");
                            token_map.remove(&token).unwrap();
                            // Looks like older curl might close the fd before
                            // sending this event, while newer curl sends this
                            // event before closing the fd. Ignore the error for
                            // now.
                            let _ = poll.deregister(&evented);
                        } else {
                            let mut e = mio::Ready::empty();
                            if events.input() {
                                e |= mio::Ready::readable();
                            }
                            if events.output() {
                                e |= mio::Ready::writable();
                            }
                            if token == 0 {
                                let token = next_token;
                                println!("ADD: {socket} / {token} / {e:?}");
                                next_token += 1;
                                t!(m.assign(socket, token));
                                token_map.insert(token, socket);
                                t!(poll.register(
                                    &evented,
                                    mio::Token(token),
                                    e,
                                    mio::PollOpt::level()
                                ));
                            } else {
                                println!("ADJUST: {socket} / {token} / {e:?}");
                                t!(poll.reregister(
                                    &evented,
                                    mio::Token(token),
                                    e,
                                    mio::PollOpt::level()
                                ));
                            }
                        }
                    }
                    Err(_) => break,
                }
            }

            if event.token() == mio::Token(0) {
                continue;
            }

            let token = event.token();
            let socket = token_map[&token.into()];
            let mut e = Events::new();
            if event.readiness().is_readable() {
                e.input(true);
            }
            if event.readiness().is_writable() {
                e.output(true);
            }
            if mio::unix::UnixReady::from(event.readiness()).is_error() {
                e.error(true);
            }
            let remaining = t!(m.action(socket, &e));
            if remaining == 0 {
                running = false;
            }
        }
    }

    let mut done = 0;
    m.messages(|m| {
        m.result().unwrap().unwrap();
        done += 1;
    });
    assert_eq!(done, 1);

    let e = t!(m.remove(e));
    assert_eq!(t!(e.response_code()), 200);
}

// Tests passing raw file descriptors to Multi::wait. The test is limited to Linux only as the
// semantics of the underlying poll(2) system call used by curl apparently differ on other
// platforms, making the test fail.
#[cfg(target_os = "linux")]
#[test]
fn waitfds() {
    use curl::multi::WaitFd;
    use std::fs::File;
    use std::os::unix::io::AsRawFd;

    let filenames = ["/dev/null", "/dev/zero", "/dev/urandom"];
    let files: Vec<File> = filenames
        .iter()
        .map(|filename| File::open(filename).unwrap())
        .collect();
    let mut waitfds: Vec<WaitFd> = files
        .iter()
        .map(|f| {
            let mut waitfd = WaitFd::new();
            waitfd.set_fd(f.as_raw_fd());
            waitfd.poll_on_read(true);
            waitfd
        })
        .collect();

    let m = Multi::new();
    let events = t!(m.wait(&mut waitfds, Duration::from_secs(1)));
    assert_eq!(events, 3);
    for waitfd in waitfds {
        assert!(waitfd.received_read());
    }
}

// Tests passing raw file descriptors to Multi::wait. The test is limited to Linux only as the
// semantics of the underlying poll(2) system call used by curl apparently differ on other
// platforms, making the test fail.
#[cfg(feature = "poll_7_68_0")]
#[cfg(target_os = "linux")]
#[test]
fn pollfds() {
    use curl::multi::WaitFd;
    use std::fs::File;
    use std::os::unix::io::AsRawFd;

    let filenames = ["/dev/null", "/dev/zero", "/dev/urandom"];
    let files: Vec<File> = filenames
        .iter()
        .map(|filename| File::open(filename).unwrap())
        .collect();
    let mut waitfds: Vec<WaitFd> = files
        .iter()
        .map(|f| {
            let mut waitfd = WaitFd::new();
            waitfd.set_fd(f.as_raw_fd());
            waitfd.poll_on_read(true);
            waitfd
        })
        .collect();

    let m = Multi::new();
    let events = t!(m.poll(&mut waitfds, Duration::from_secs(1)));
    assert_eq!(events, 3);
    for waitfd in waitfds {
        assert!(waitfd.received_read());
    }
}

#[cfg(all(feature = "static-curl", any(target_os = "linux", target_os = "macos")))]
#[test]
fn readable_socket_above_select_limit() {
    use curl::multi::WaitFd;
    use std::io::Write;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::os::unix::net::UnixStream;

    let (reader, mut writer) = t!(UnixStream::pair());
    // Duplicate just one socket beyond the range representable by fd_set.
    let fd = unsafe {
        libc::fcntl(
            reader.as_raw_fd(),
            libc::F_DUPFD_CLOEXEC,
            libc::FD_SETSIZE as libc::c_int,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINVAL) {
            // The process's open file limit is too low for this test.
            return;
        }
        panic!("failed to duplicate socket: {}", err);
    }
    // fcntl returned a new descriptor owned by this test.
    let high = unsafe { UnixStream::from_raw_fd(fd) };
    t!(writer.write_all(b"x"));

    let mut fds = [WaitFd::new()];
    fds[0].set_fd(high.as_raw_fd());
    fds[0].poll_on_read(true);
    let multi = Multi::new();
    let timeout = Duration::from_secs(1);
    #[cfg(feature = "poll_7_68_0")]
    {
        assert_eq!(t!(multi.poll(&mut fds, timeout)), 1);
        assert!(fds[0].received_read());
    }
    assert_eq!(t!(multi.wait(&mut fds, timeout)), 1);
    assert!(fds[0].received_read());
}

#[test]
fn drop_easy_handle_before_multi() -> Result<(), Box<dyn Error>> {
    // Set up basically any request.
    let mut easy = Easy::new();
    easy.url("http://example.org")?;

    // Set up a multi with any socket callback.
    let mut multi = Multi::new();
    multi.socket_function(|_, _, _| {})?;

    // Attach the easy handle to the multi handle.
    let handle = multi.add(easy)?;

    // Execute the initial steps of establishing a socket, but without waiting
    // for the request to fully finish.
    multi.perform()?;
    multi.wait(&mut [], Duration::from_secs(1))?;
    multi.perform()?;

    // Drop the multi handle. This will free the callback functions, leaving
    // curl with dangling pointers.
    drop(multi);

    // This should not segfault!
    drop(handle);

    Ok(())
}
