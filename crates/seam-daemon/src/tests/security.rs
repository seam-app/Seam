use super::*;
use crate::config::Config;
use seam_net::JoinError;

#[test]
fn removed_member_closes_joins_and_cannot_rejoin_with_the_old_code() {
    let owner_id = Uuid::from_u128(701);
    let member_id = Uuid::from_u128(702);
    let owner_dir = temp_config_dir("sec01-owner");
    let member_dir = temp_config_dir("sec01-member");

    let (_om, ob) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (_mm, mb) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

    // This test is about the removal, not the owner's limit on failed attempts. The removed
    // member's own reconnect attempts and every refused join count against that limit; with
    // the default of five the joins below were sometimes turned away before the handshake.
    let mut owner_opts = loopback_start_opts(owner_id, "Owner");
    owner_opts.ip_backoff.threshold = 10_000;
    let owner = Engine::start_with_backend(owner_dir.clone(), ob, owner_opts).unwrap();
    let member = Engine::start_with_backend(
        member_dir.clone(),
        mb,
        loopback_start_opts(member_id, "Member"),
    )
    .unwrap();

    let code = owner.create_space("SecSpace", None).unwrap();
    let owner_addr = owner.listen_addr().unwrap();
    assert!(owner.snapshot().space.unwrap().allow_joins);
    assert!(!owner.snapshot().joins_closed_by_removal);

    member.join_space_at(&code, None, &[owner_addr]).unwrap();
    let wait = Duration::from_secs(5);
    assert!(wait_until(wait, || {
        owner.snapshot().peers.iter().any(|p| p.id == member_id && p.online)
    }));

    // Remove member: joins close, the snapshot says why, and the join code is a new one.
    owner.remove_member(member_id).unwrap();
    let snap = owner.snapshot();
    assert!(!snap.space.as_ref().unwrap().allow_joins);
    assert!(snap.joins_closed_by_removal);
    let new_code = snap.space.unwrap().code;
    assert_ne!(new_code, code);

    // Wait for member to notice removal.
    assert!(wait_until(wait, || member.snapshot().space.is_none()));

    // 1. With the code it knows, the removed member no longer has the join secret at all.
    let err = member.join_space_at(&code, None, &[owner_addr]).unwrap_err();
    assert_eq!(err, JoinError::WrongCredentials);

    // 2. The removed key stays on the owner's denylist for as long as joins are closed: even
    //    with the new code it is told that it was removed.
    let cfg = Config::load_or_create(&owner_dir, None, None).unwrap();
    assert_eq!(cfg.revoked_static_pubs.len(), 1);
    let err2 = member.join_space_at(&new_code, None, &[owner_addr]).unwrap_err();
    assert_eq!(err2, JoinError::Removed);

    // 3. Turning "Allow new computers" on again clears the denylist, and still does not let
    //    the old code in (SEAM-08-25). Re-admission takes the new code, from the owner.
    owner.set_allow_joins(true).unwrap();
    assert!(!owner.snapshot().joins_closed_by_removal);
    let cfg = Config::load_or_create(&owner_dir, None, None).unwrap();
    assert!(cfg.revoked_static_pubs.is_empty());
    let err3 = member.join_space_at(&code, None, &[owner_addr]).unwrap_err();
    assert_eq!(err3, JoinError::WrongCredentials);
    member.join_space_at(&new_code, None, &[owner_addr]).unwrap();
    assert!(wait_until(wait, || {
        owner.snapshot().peers.iter().any(|p| p.id == member_id && p.online)
    }));

    member.shutdown();
    owner.shutdown();
    let _ = std::fs::remove_dir_all(owner_dir);
    let _ = std::fs::remove_dir_all(member_dir);
}

#[test]
fn remote_audio_output_redirect_raises_visible_notice_and_snapshot_field() {
    let a_id = Uuid::from_u128(711);
    let b_id = Uuid::from_u128(712);
    let a_dir = temp_config_dir("sec10-a");
    let b_dir = temp_config_dir("sec10-b");

    let (_am, ab) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (_bm, bb) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

    let a = Engine::start_with_backend(a_dir.clone(), ab, loopback_start_opts(a_id, "A")).unwrap();
    let b = Engine::start_with_backend(b_dir.clone(), bb, loopback_start_opts(b_id, "B")).unwrap();

    let code = a.create_space("AudioNotice", None).unwrap();
    b.join_space_at(&code, None, &[a.listen_addr().unwrap()]).unwrap();
    let wait = Duration::from_secs(5);
    assert!(wait_until(wait, || {
        a.snapshot().peers.iter().any(|p| p.id == b_id && p.online)
            && b.snapshot().peers.iter().any(|p| p.id == a_id && p.online)
    }));

    // Verify audio_send_enabled still defaults to true.
    assert!(a.snapshot().options.audio_send_enabled);
    assert!(a.snapshot().audio_redirected_by.is_none());

    // B switches audio_output_host to itself -> A begins sending audio and MUST get a visible notice.
    let mut a_events = a.subscribe();
    b.set_audio_output_host(Some(b_id)).unwrap();

    assert!(wait_until(wait, || a.snapshot().audio_redirected_by == Some(b_id)));
    // The normal case must not raise an error toast.
    std::thread::sleep(Duration::from_millis(200));
    while let Ok(event) = a_events.try_recv() {
        assert!(!matches!(event, crate::EngineEvent::Error(_)), "unexpected error event: {event:?}");
    }

    // Dismissing the notice clears Snapshot.audio_redirected_by.
    a.dismiss_notice();
    assert!(a.snapshot().audio_redirected_by.is_none());

    b.shutdown();
    a.shutdown();
    let _ = std::fs::remove_dir_all(a_dir);
    let _ = std::fs::remove_dir_all(b_dir);
}
