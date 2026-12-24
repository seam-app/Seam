use super::*;
use seam_clipboard::{FilePromise, PromisedEntry};

/// Focus can warm a small selection. Large selections require a matching OS paste request.
pub(super) const PREFETCH_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct LocalFiles {
    pub transfer_id: u64,
    pub specs: Arc<Vec<OutboundFileSpec>>,
    pub entries: Arc<Vec<PromisedEntry>>,
    pub id: ContentId,
}

impl LocalFiles {
    pub fn snapshot(paths: &[PathBuf], limit: u64) -> Result<Self, String> {
        let mut specs = collect_outbound_files(paths, limit)?;
        let mut entries = Vec::with_capacity(specs.len());
        let mut hashes = Vec::with_capacity(specs.len());
        for spec in &mut specs {
            let Some(OutboundFileSource::Disk(path)) = &spec.source else {
                return Err("missing source path".into());
            };
            let stamp = seam_net::bulk::DiskStamp::for_path(path, spec.is_dir, spec.size)
                .map_err(|e| format!("cannot identify {}: {e}", path.display()))?;
            let mut hash = blake3::Hasher::new();
            hash.update(path.as_os_str().as_encoded_bytes());
            hash.update(&stamp.modified_ns.to_le_bytes());
            hash.update(&stamp.file_id.to_le_bytes());
            hashes.push((
                spec.rel_path.clone(),
                spec.is_dir,
                spec.size,
                *hash.finalize().as_bytes(),
            ));
            entries.push(PromisedEntry {
                rel_path: spec.rel_path.clone(),
                is_dir: spec.is_dir,
                size: spec.size,
                modified_ms: (stamp.modified_ns / 1_000_000) as u64,
            });
            if !spec.is_dir {
                spec.source = Some(OutboundFileSource::PromisedDisk(path.clone(), stamp));
            }
        }
        Ok(Self {
            transfer_id: 0,
            specs: Arc::new(specs),
            entries: Arc::new(entries),
            id: content_id_files(&hashes),
        })
    }

    fn send(&self, meta: &ClipboardMeta, peer: HostId, send: &SendPeerFn) -> bool {
        let mut start = 0;
        while start < self.entries.len() {
            let mut bytes = 0;
            let count = self.entries[start..]
                .iter()
                .take_while(|entry| {
                    bytes += entry.rel_path.len() + 32;
                    bytes < seam_proto::MAX_FRAME_SIZE - 1024
                })
                .count();
            let end = start + count;
            if count == 0
                || !send(
                    peer,
                    Message::ClipboardFileOffer {
                        meta: meta.clone(),
                        content_id: self.id,
                        transfer_id: self.transfer_id,
                        offset: start as u32,
                        last: end == self.entries.len(),
                        entries: self.entries[start..end].to_vec(),
                    },
                )
            {
                return false;
            }
            start = end;
        }
        true
    }
}

pub(super) struct PartialOffer {
    seq: u64,
    transfer_id: u64,
    id: ContentId,
    entries: Vec<PromisedEntry>,
    path_bytes: usize,
}

pub(super) struct RemoteFiles {
    pub id: ContentId,
    pub from: HostId,
    pub seq: u64,
    pub transfer_id: u64,
    pub total_bytes: u64,
    pub promise: Arc<FilePromise>,
}

impl ClipboardManager {
    pub(super) fn withdraw_local_files(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(files) = st.local_files.as_ref() else {
            return;
        };
        let tid = files.transfer_id;
        if let Some(send) = &st.send_peer {
            for peer in &st.peers {
                send(
                    *peer,
                    Message::ClipboardFileUnavailable {
                        origin: st.local_id,
                        transfer_id: tid,
                    },
                );
            }
        }
        st.retire_files(&self.transfers, "Clipboard offer withdrawn");
        for ui in st.cancel_all_outbound() {
            self.transfers
                .finish_with_state(&ui, TransferState::Cancelled);
        }
        st.local_content = None;
        st.latest_offer = None;
        st.last_local_content_id = None;
        self.has_pending_local_offer.store(false, Ordering::Release);
    }

    pub(super) fn announce_files(
        &self,
        peer: HostId,
        files: &LocalFiles,
        meta: &ClipboardMeta,
        send: &SendPeerFn,
    ) {
        let ui = outbound_ui(peer, files.transfer_id);
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st
                .local_files
                .as_ref()
                .is_some_and(|f| f.transfer_id == files.transfer_id)
                || st.peer_delivered.get(&peer) == Some(&files.id)
            {
                return;
            }
            st.waiting.insert(peer, files.transfer_id);
            self.transfers.insert(
                ui.clone(),
                meta.summary_name.clone(),
                meta.total_bytes,
                peer,
                TransferDirection::Out,
                TransferState::Offered,
            );
        }
        if !files.send(meta, peer, send) {
            self.transfers.finish_with_state(&ui, TransferState::Failed);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn receive_files(
        self: &Arc<Self>,
        from: HostId,
        meta: ClipboardMeta,
        id: ContentId,
        transfer_id: u64,
        offset: u32,
        last: bool,
        entries: Vec<PromisedEntry>,
    ) {
        if meta.origin != from
            || meta.seq == 0
            || meta.seq >= MAX_WIRE_SEQ
            || transfer_id == 0
            || meta.kind != ClipboardKind::Files
            || entries.is_empty()
        {
            return;
        }
        let promise = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.is_valid_wire_seq(meta.seq) {
                return;
            }
            if !st.enabled || meta.total_bytes > st.max_file_bytes() {
                if last {
                    if let Some(send) = &st.send_peer {
                        send(
                            from,
                            Message::ClipboardFileUnavailable {
                                origin: from,
                                transfer_id,
                            },
                        );
                    }
                }
                return;
            }
            if transfer_id <= st.cancelled_inbound.get(&from).copied().unwrap_or(0)
                || st
                    .latest_offer
                    .as_ref()
                    .is_some_and(|cur| !clipboard_meta_precedes(&meta, cur))
                || meta.seq < st.last_applied_seq
                || (meta.seq == st.last_applied_seq
                    && st.peer_delivered.contains_key(&from)
                    && st.latest_offer.as_ref().is_none_or(|m| m.seq < meta.seq))
            {
                return;
            }
            if offset == 0 {
                if !st.allow_offer_from(from) {
                    tracing::warn!(%from, seq = meta.seq, "rate-limiting ClipboardFileOffer from peer");
                    return;
                }
                st.partial_offers.insert(
                    from,
                    PartialOffer {
                        seq: meta.seq,
                        transfer_id,
                        id,
                        entries: Vec::new(),
                        path_bytes: 0,
                    },
                );
            }
            let Some(part) = st.partial_offers.get_mut(&from) else {
                return;
            };
            part.path_bytes += entries.iter().map(|e| e.rel_path.len()).sum::<usize>();
            if part.path_bytes > 256 * 1024
                || part.seq != meta.seq
                || part.transfer_id != transfer_id
                || part.id != id
                || offset as usize != part.entries.len()
                || part.entries.len() + entries.len() > MAX_BULK_FILES_PER_TRANSFER
            {
                st.partial_offers.remove(&from);
                return;
            }
            part.entries.extend(entries);
            if !last {
                return;
            }
            let entries = st.partial_offers.remove(&from).unwrap().entries;
            if !valid_tree(&entries, &meta) {
                if let Some(send) = &st.send_peer {
                    send(
                        from,
                        Message::ClipboardFileUnavailable {
                            origin: from,
                            transfer_id,
                        },
                    );
                }
                return;
            }
            st.retire_files(&self.transfers, "Clipboard offer superseded");
            for ui in st.cancel_all_outbound() {
                self.transfers
                    .finish_with_state(&ui, TransferState::Cancelled);
            }
            st.lamport_seq = st.lamport_seq.max(meta.seq);
            st.latest_offer = Some(meta.clone());
            st.last_applied_seq = meta.seq;
            st.local_content = None;
            st.suppressed_content_ids.clear();
            st.peer_delivered.clear();
            self.has_pending_local_offer.store(false, Ordering::Release);
            let weak = Arc::downgrade(self);
            let cancel_mgr = weak.clone();
            let seq = meta.seq;
            let promise = Arc::new(
                FilePromise::new(entries, move || {
                    let Some(mgr) = weak.upgrade() else {
                        return false;
                    };
                    let send = {
                        let st = mgr.state.lock().unwrap_or_else(|e| e.into_inner());
                        if !st.enabled
                            || !st
                                .remote_files
                                .as_ref()
                                .is_some_and(|f| (f.from, f.transfer_id) == (from, transfer_id))
                        {
                            return false;
                        }
                        st.send_peer.clone()
                    };
                    let sent = send.is_some_and(|s| {
                        s(from, Message::ClipboardFileRequest { seq, transfer_id })
                    });
                    if !sent {
                        mgr.transfers.finish_with_state(
                            &DaemonBulkHandler::inbound_ui_id(from, transfer_id),
                            TransferState::Failed,
                        );
                    }
                    sent
                })
                .with_cancel(move || {
                    if let Some(mgr) = cancel_mgr.upgrade() {
                        mgr.cancel_transfer(Some(&DaemonBulkHandler::inbound_ui_id(
                            from,
                            transfer_id,
                        )));
                    }
                }),
            );
            st.remote_files = Some(RemoteFiles {
                id,
                from,
                seq,
                transfer_id,
                total_bytes: meta.total_bytes,
                promise: promise.clone(),
            });
            self.transfers.insert(
                DaemonBulkHandler::inbound_ui_id(from, transfer_id),
                sanitize_name(&meta.summary_name, MAX_SUMMARY_NAME_LEN, "Clipboard"),
                meta.total_bytes,
                from,
                TransferDirection::In,
                TransferState::Offered,
            );
            promise
        };
        if let Err(err) = self.backend.offer_files(promise.clone()) {
            tracing::warn!(%err, "clipboard promise unavailable; fetching real file paths");
            promise.use_eager_fallback();
            let _ = promise.request();
        } else {
            self.history.saw_something_else();
            if meta.total_bytes <= PREFETCH_BYTES {
                self.prefetch_pending.store(true, Ordering::Release);
                self.prefetch_if_focused();
            }
        }
    }

    pub(super) fn prefetch_if_focused(&self) {
        if !self.locally_focused.load(Ordering::Acquire)
            || !self.prefetch_pending.swap(false, Ordering::AcqRel)
        {
            return;
        }
        let promise = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.remote_files
                .as_ref()
                .filter(|_| {
                    st.enabled
                        && st
                            .latest_offer
                            .as_ref()
                            .is_some_and(|m| m.total_bytes <= PREFETCH_BYTES)
                })
                .map(|f| f.promise.clone())
        };
        if let Some(p) = promise {
            let _ = p.request();
        }
    }
}

pub(super) fn valid_tree(entries: &[PromisedEntry], meta: &ClipboardMeta) -> bool {
    let mut seen = HashMap::new();
    let mut total = 0u64;
    let mut count = 0;
    for entry in entries {
        let Ok(path) = validate_and_sanitize_rel_path(&entry.rel_path) else {
            return false;
        };
        if path_to_forward_slashes(&path) != entry.rel_path {
            return false;
        }
        if let Some((parent, _)) = entry.rel_path.rsplit_once('/') {
            if seen.get(&parent.to_lowercase()) != Some(&(parent, true)) {
                return false;
            }
        }
        if seen
            .insert(
                entry.rel_path.to_lowercase(),
                (entry.rel_path.as_str(), entry.is_dir),
            )
            .is_some()
        {
            return false;
        }
        if entry.is_dir {
            if entry.size != 0 {
                return false;
            }
        } else {
            let Some(sum) = total.checked_add(entry.size) else {
                return false;
            };
            total = sum;
            count += 1;
        }
    }
    total == meta.total_bytes && count == meta.file_count
}

pub(super) fn outbound_ui(peer: HostId, id: u64) -> String {
    format!("out-{peer}-{id}")
}

impl ClipboardState {
    pub(super) fn retire_files(&mut self, tracker: &TransferTracker, reason: &str) {
        self.local_files = None;
        for (peer, id) in self.waiting.drain() {
            tracker.finish_with_state(&outbound_ui(peer, id), TransferState::Cancelled);
        }
        if let Some(old) = self.remote_files.take() {
            old.promise.fail(reason);
            if let Some(a) = self
                .active_inbound
                .get(&old.from)
                .filter(|a| a.transfer_id == old.transfer_id)
            {
                a.cancel.stop();
            }
            tracker.finish_with_state(
                &DaemonBulkHandler::inbound_ui_id(old.from, old.transfer_id),
                TransferState::Cancelled,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_fragments_fit_existing_control_frames_and_preserve_entry_order() {
        let peer = HostId::nil();
        let entries: Vec<_> = (0..2000)
            .map(|i| PromisedEntry {
                rel_path: format!("a-file-with-a-long-enough-name-for-multiple-frames-{i}.bin"),
                is_dir: false,
                size: 1,
                modified_ms: 7,
            })
            .collect();
        let files = LocalFiles {
            transfer_id: 1,
            specs: Arc::default(),
            entries: Arc::new(entries),
            id: [9; 32],
        };
        let meta = ClipboardMeta {
            seq: 2,
            origin: peer,
            kind: ClipboardKind::Files,
            summary_name: "files".into(),
            total_bytes: 2000,
            file_count: 2000,
        };
        let output = Arc::new(Mutex::new(Vec::new()));
        let frames = output.clone();
        let send: SendPeerFn = Arc::new(move |_, msg| {
            frames
                .lock()
                .unwrap()
                .push(seam_proto::encode_message(&msg).unwrap());
            true
        });
        assert!(files.send(&meta, peer, &send));
        let frames = output.lock().unwrap();
        assert!(frames.len() > 1);
        let mut all = Vec::new();
        for (i, frame) in frames.iter().enumerate() {
            let Message::ClipboardFileOffer {
                entries,
                offset,
                last,
                ..
            } = seam_proto::decode_message(frame).unwrap()
            else {
                panic!("expected file offer")
            };
            assert_eq!(offset as usize, all.len());
            assert_eq!(last, i + 1 == frames.len());
            all.extend(entries);
        }
        assert_eq!(&all, files.entries.as_ref());
        assert!(valid_tree(&all, &meta));
        all[1].rel_path = all[0].rel_path.to_uppercase();
        assert!(!valid_tree(&all, &meta));
        all[1].rel_path = "../escape".into();
        assert!(!valid_tree(&all, &meta));
    }
}
