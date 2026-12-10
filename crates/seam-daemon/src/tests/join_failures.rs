//! Why a join failed, and how soon the joiner is told. Two real engines over loopback with mock
//! devices. mDNS cannot run on loopback, so `join_space_with_discovered` plays the browse: each
//! candidate stands for one computer whose advertisement carried the tag of the typed join code.

use std::net::SocketAddr;
use std::time::Instant;

use super::*;
use crate::JoinError;

struct Pair {
    owner: Engine,
    joiner: Engine,
    dirs: Vec<std::path::PathBuf>,
}

impl Pair {
    fn start(label: &str, seed: u128, owner_opts: impl FnOnce(&mut EngineStartOptions)) -> Self {
        let owner_dir = temp_config_dir(&format!("{label}-owner"));
        let joiner_dir = temp_config_dir(&format!("{label}-joiner"));
        let (_om, ob) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (_jm, jb) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);
        let mut opts = loopback_start_opts(Uuid::from_u128(seed), "Owner");
        owner_opts(&mut opts);
        let owner = Engine::start_with_backend(owner_dir.clone(), ob, opts).unwrap();
        let joiner = Engine::start_with_backend(
            joiner_dir.clone(),
            jb,
            loopback_start_opts(Uuid::from_u128(seed + 1), "Joiner"),
        )
        .unwrap();
        Self {
            owner,
            joiner,
            dirs: vec![owner_dir, joiner_dir],
        }
    }

    fn finish(self) {
        self.owner.shutdown();
        self.joiner.shutdown();
        for dir in self.dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Run a join that must fail, and return the reason and how long it took.
fn failed(join: impl FnOnce() -> Result<(), JoinError>) -> (JoinError, Duration) {
    let started = Instant::now();
    let err = join().expect_err("the join must fail");
    let took = started.elapsed();
    eprintln!("join failure timing: {err:?} after {took:?}");
    (err, took)
}

/// Derive the join key for `code` and `password` ahead of a timed join. The key is cached, so
/// the bound then measures the network path and not Argon2, which is several times slower in a
/// debug build than in the app.
fn warm(code: &str, password: Option<&str>) {
    let _ = seam_net::SpaceSecret::from_code_and_password(code, password);
}

/// The owner's limit on failed attempts is not what most of these tests are about. A removed
/// computer's own reconnect attempts count against it, and so does every "joins closed" answer;
/// with the default limit a later join can be turned away before the handshake.
fn no_rate_limit(opts: &mut EngineStartOptions) {
    opts.ip_backoff.threshold = 10_000;
}

/// A loopback address on which nothing listens.
fn dead_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

#[test]
fn wrong_password_for_an_advertised_space_is_named_within_two_seconds() {
    let pair = Pair::start("join-wrong-pw", 9_100, no_rate_limit);
    let code = pair.owner.create_space("Desk", Some("right-pw".to_string())).unwrap();
    let owner_addr = pair.owner.listen_addr().unwrap();
    warm(&code, Some("wrong-pw"));
    warm(&code, None);

    let (err, took) = failed(|| {
        pair.joiner.join_space_with_discovered(
            &code,
            Some("wrong-pw".to_string()),
            vec![vec![owner_addr]],
        )
    });
    assert_eq!(err, JoinError::WrongPassword);
    assert_eq!(err.to_string(), "wrongPassword");
    assert!(took < Duration::from_secs(2), "wrong password took {took:?}");

    // No password at all against a Space that has one is the same case.
    let (err, took) = failed(|| {
        pair.joiner
            .join_space_with_discovered(&code, None, vec![vec![owner_addr]])
    });
    assert_eq!(err, JoinError::WrongPassword);
    assert!(took < Duration::from_secs(2), "missing password took {took:?}");
    assert!(pair.joiner.snapshot().space.is_none());

    // The right password still joins, and at once.
    let started = Instant::now();
    pair.joiner
        .join_space_with_discovered(&code, Some("right-pw".to_string()), vec![vec![owner_addr]])
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(pair.joiner.snapshot().space.is_some());
    pair.finish();
}

#[test]
fn wrong_password_over_a_typed_address_stays_wrong_code_or_password_and_is_fast() {
    let pair = Pair::start("join-wrong-ip", 9_110, no_rate_limit);
    let code = pair.owner.create_space("Desk", Some("right-pw".to_string())).unwrap();
    let owner_addr = pair.owner.listen_addr().unwrap();
    warm(&code, Some("wrong-pw"));

    // Over a typed address the code does not select the Space, so the two cannot be told apart.
    let (err, took) = failed(|| {
        pair.joiner
            .join_space_at(&code, Some("wrong-pw".to_string()), &[owner_addr])
    });
    assert_eq!(err, JoinError::WrongCredentials);
    assert!(took < Duration::from_secs(1), "took {took:?}");
    pair.finish();
}

#[test]
fn a_code_that_nothing_advertises_is_reported_as_space_not_found() {
    let pair = Pair::start("join-wrong-code", 9_120, no_rate_limit);
    let code = pair.owner.create_space("Desk", Some("right-pw".to_string())).unwrap();
    let mut wrong_code = seam_net::generate_join_code();
    if wrong_code == code {
        wrong_code = seam_net::generate_join_code();
    }
    warm(&wrong_code, Some("right-pw"));

    // The owner is up, but its advertisement carries the tag of another code: nothing matches.
    let (err, took) = failed(|| {
        pair.joiner
            .join_space_with_discovered(&wrong_code, Some("right-pw".to_string()), Vec::new())
    });
    assert_eq!(err, JoinError::SpaceNotFound);
    assert_eq!(err.to_string(), "spaceNotFound");
    // The whole discovery window (4 s) is spent looking, and no more than that.
    assert!(took < Duration::from_millis(4500), "wrong code took {took:?}");

    // A code of the wrong shape cannot belong to any Space and needs no search.
    let (err, took) = failed(|| pair.joiner.join_space_with_discovered("???", None, Vec::new()));
    assert_eq!(err, JoinError::SpaceNotFound);
    assert!(took < Duration::from_millis(500));
    pair.finish();
}

#[test]
fn closed_joins_are_named_within_a_second_and_only_to_someone_with_the_password() {
    let pair = Pair::start("join-closed", 9_130, no_rate_limit);
    let code = pair.owner.create_space("Desk", Some("right-pw".to_string())).unwrap();
    let owner_addr = pair.owner.listen_addr().unwrap();
    pair.owner.set_allow_joins(false).unwrap();
    warm(&code, Some("wrong-pw"));

    // Over a typed address.
    let (err, took) = failed(|| {
        pair.joiner
            .join_space_at(&code, Some("right-pw".to_string()), &[owner_addr])
    });
    assert_eq!(err, JoinError::JoinsClosed);
    assert!(took < Duration::from_secs(1), "joins closed took {took:?}");

    // Through an advertisement the joiner still remembers.
    let (err, took) = failed(|| {
        pair.joiner.join_space_with_discovered(
            &code,
            Some("right-pw".to_string()),
            vec![vec![owner_addr]],
        )
    });
    assert_eq!(err, JoinError::JoinsClosed);
    assert!(took < Duration::from_secs(1), "joins closed took {took:?}");

    // Without the password the owner does not say that joining is closed.
    let (err, took) = failed(|| {
        pair.joiner
            .join_space_at(&code, Some("wrong-pw".to_string()), &[owner_addr])
    });
    assert_eq!(err, JoinError::WrongCredentials);
    assert!(took < Duration::from_secs(1), "took {took:?}");

    // A Space that has closed joining stops advertising its code, so a plain join finds nothing.
    let (err, _) = failed(|| {
        pair.joiner
            .join_space_with_discovered(&code, Some("right-pw".to_string()), Vec::new())
    });
    assert_eq!(err, JoinError::SpaceNotFound);
    pair.finish();
}

#[test]
fn a_removed_computer_is_told_that_joining_is_closed() {
    let pair = Pair::start("join-removed", 9_140, no_rate_limit);
    let code = pair.owner.create_space("Desk", None).unwrap();
    let owner_addr = pair.owner.listen_addr().unwrap();
    let joiner_id = Uuid::from_u128(9_141);
    pair.joiner.join_space_at(&code, None, &[owner_addr]).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        pair.owner.snapshot().peers.iter().any(|p| p.id == joiner_id && p.online)
    }));

    pair.owner.remove_member(joiner_id).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        pair.joiner.snapshot().space.is_none()
    }));

    let (err, took) = failed(|| pair.joiner.join_space_at(&code, None, &[owner_addr]));
    assert_eq!(err, JoinError::JoinsClosed);
    assert!(took < Duration::from_secs(1), "took {took:?}");
    pair.finish();
}

#[test]
fn dead_addresses_of_an_advertised_computer_do_not_delay_the_join() {
    let pair = Pair::start("join-dead-addrs", 9_150, no_rate_limit);
    let code = pair.owner.create_space("Desk", None).unwrap();
    let owner_addr = pair.owner.listen_addr().unwrap();

    // Two addresses that do not answer come first, as another adapter's addresses would.
    let started = Instant::now();
    pair.joiner
        .join_space_with_discovered(&code, None, vec![vec![dead_addr(), dead_addr(), owner_addr]])
        .unwrap();
    let took = started.elapsed();
    eprintln!("join timing: joined past two dead addresses after {took:?}");
    assert!(took < Duration::from_secs(2), "join past dead addresses took {took:?}");
    pair.finish();
}

#[test]
fn an_advertised_computer_that_cannot_be_reached_is_reported_as_unreachable() {
    let pair = Pair::start("join-unreachable", 9_160, no_rate_limit);
    let code = pair.owner.create_space("Desk", None).unwrap();

    let (err, took) = failed(|| {
        pair.joiner
            .join_space_with_discovered(&code, None, vec![vec![dead_addr()]])
    });
    assert_eq!(err, JoinError::Unreachable);
    assert!(took < Duration::from_millis(3500), "unreachable took {took:?}");

    // A typed address that does not answer is the same failure.
    let (err, took) = failed(|| pair.joiner.join_space_at(&code, None, &[dead_addr()]));
    assert_eq!(err, JoinError::Unreachable);
    assert!(took < Duration::from_millis(3500), "unreachable address took {took:?}");
    pair.finish();
}

#[test]
fn the_owners_rate_limit_is_reported_as_too_many_attempts_and_then_lifts() {
    let pair = Pair::start("join-throttled", 9_170, |opts| {
        opts.ip_backoff = seam_net::IpBackoffConfig {
            threshold: 2,
            base_backoff: Duration::from_secs(2),
            ..seam_net::IpBackoffConfig::default()
        };
    });
    let code = pair.owner.create_space("Desk", Some("right-pw".to_string())).unwrap();
    let owner_addr = pair.owner.listen_addr().unwrap();
    let join = |password: &str| {
        pair.joiner.join_space_with_discovered(
            &code,
            Some(password.to_string()),
            vec![vec![owner_addr]],
        )
    };

    assert_eq!(join("wrong-1").unwrap_err(), JoinError::WrongPassword);
    assert_eq!(join("wrong-2").unwrap_err(), JoinError::WrongPassword);

    // The limit is active now. Even the right password is turned away, and the joiner must be
    // told why instead of "wrong password".
    let (err, took) = failed(|| join("right-pw"));
    assert_eq!(err, JoinError::TooManyAttempts);
    assert!(took < Duration::from_secs(2), "rate limit answer took {took:?}");

    std::thread::sleep(Duration::from_millis(2100));
    join("right-pw").expect("the right password joins once the limit has passed");
    pair.finish();
}

#[test]
fn a_join_that_is_still_searching_can_be_cancelled() {
    let pair = Pair::start("join-cancel", 9_180, no_rate_limit);
    let code = pair.owner.create_space("Desk", None).unwrap();

    // Nothing to cancel: must not disturb the next join.
    pair.joiner.cancel_join();

    let started = Instant::now();
    let err = std::thread::scope(|scope| {
        let searching =
            scope.spawn(|| pair.joiner.join_space_with_discovered(&code, None, Vec::new()));
        std::thread::sleep(Duration::from_millis(300));
        pair.joiner.cancel_join();
        searching.join().unwrap().unwrap_err()
    });
    assert_eq!(err, JoinError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(1), "cancel took {:?}", started.elapsed());
    assert!(pair.joiner.snapshot().space.is_none());

    // The joiner is usable afterwards.
    pair.joiner
        .join_space_at(&code, None, &[pair.owner.listen_addr().unwrap()])
        .unwrap();
    pair.finish();
}
