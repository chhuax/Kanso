use super::*;
use crate::wire::{Frame, crc16, header, packet};
use std::collections::VecDeque;

#[test]
fn crc_and_split_sentinel() {
    assert_eq!(crc16(b"123456789"), 0x31c3);
    for split in 0..20 {
        let mut sentinel = Sentinel::default();
        let mut terminal = Vec::new();
        let handshake = header(0, 0);
        assert_eq!(sentinel.feed(&handshake[..split], &mut terminal), None);
        assert_eq!(
            sentinel.feed(&handshake[split..], &mut terminal),
            Some(Handshake::Receive)
        );
        assert!(terminal.ends_with(b"\r\x1b[2K"));
    }
}

#[test]
fn memory_transfer_every_byte_value_and_fragmentation() {
    for (fragment, len) in [(1, 65_537), (7, 65_537), (64, 300_003), (4096, 300_003)] {
        let source: Vec<u8> = (0..len).map(|index| index as u8).collect();
        let mut sender = Machine::new(Handshake::Send);
        let mut receiver = Machine::new(Handshake::Receive);
        let mut pending = VecDeque::new();
        let mut saved = Vec::new();
        let mut offset = 0;
        let mut offered = false;
        let mut finished = 0;
        pending.extend(sender.start().into_iter().map(|action| (true, action)));
        pending.extend(receiver.start().into_iter().map(|action| (false, action)));
        while let Some((sending, action)) = pending.pop_front() {
            let machine = if sending { &mut sender } else { &mut receiver };
            let actions = match action {
                Action::Send(bytes) => {
                    let peer = if sending { &mut receiver } else { &mut sender };
                    for chunk in bytes.chunks(fragment) {
                        pending.extend(
                            peer.receive(chunk)
                                .into_iter()
                                .map(|action| (!sending, action)),
                        );
                    }
                    vec![]
                }
                Action::PickFiles | Action::NextFile => {
                    let file = (!offered).then(|| FileInfo {
                        name: "数据.bin".into(),
                        size: Some(source.len() as u64),
                    });
                    offered = true;
                    machine.next_file(file)
                }
                Action::Offer(_) => machine.accept(),
                Action::Read | Action::ReadBlock(_) => {
                    let size = if let Action::ReadBlock(size) = action {
                        size
                    } else {
                        BLOCK_SIZE
                    };
                    let end = (offset + size).min(source.len());
                    let actions = machine.read(&source[offset..end]);
                    offset = end;
                    actions
                }
                Action::Write(bytes) => {
                    saved.extend(bytes);
                    machine.written()
                }
                Action::Finished {
                    error, cancelled, ..
                } => {
                    assert_eq!(error, None);
                    assert!(!cancelled);
                    finished += 1;
                    vec![]
                }
                _ => vec![],
            };
            pending.extend(actions.into_iter().map(|action| (sending, action)));
        }
        assert_eq!(finished, 2);
        assert_eq!(saved, source);
    }
}

#[test]
fn disk_error_precedes_eof_and_later_protocol_error() {
    let mut receiver = Machine::new(Handshake::Receive);
    receiver.start();
    receiver.receive(&header(4, 0));
    receiver.receive(&packet(b"a\0", b'k'));
    receiver.accept();
    let bytes = [header(10, 0), packet(b"content", b'h'), header(11, 7)].concat();
    assert_eq!(
        receiver.receive(&bytes),
        vec![Action::Write(b"content".to_vec())]
    );
    receiver.skip(Some("disk full".into()));
    let actions = receiver.fail("network closed".into());
    assert!(
        matches!(actions.last(), Some(Action::Finished { error: Some(error), .. }) if error == "disk full")
    );
    assert!(receiver.cancel().is_empty());
}

#[test]
fn peer_cancel_is_not_echoed_and_timeout_is_injected() {
    let mut receiver = Machine::new(Handshake::Receive);
    receiver.start();
    assert!(matches!(
        receiver.receive(&[0x18; 8]).as_slice(),
        [Action::Finished {
            cancelled: true,
            ..
        }]
    ));
    let mut receiver = Machine::new(Handshake::Receive);
    receiver.start();
    assert!(receiver.tick(59999).is_empty());
    assert!(matches!(
        receiver.tick(1).last(),
        Some(Action::Finished { error: Some(_), .. })
    ));
}

#[test]
fn finish_keeps_shell_output_in_same_read() {
    for suffix in [b"OO$ ".as_slice(), b"$ "] {
        let mut receiver = Machine::new(Handshake::Receive);
        receiver.start();
        let actions = receiver.receive(&[header(8, 0), suffix.to_vec()].concat());
        assert!(matches!(actions.last(), Some(Action::Finished { .. })));
        assert_eq!(receiver.take_remainder(), b"$ ");
    }
    let mut receiver = Machine::new(Handshake::Receive);
    receiver.start();
    receiver.receive(&header(8, 0));
    assert!(receiver.receive(b"O").is_empty());
    assert!(matches!(
        receiver.receive(b"O$ ").last(),
        Some(Action::Finished { .. })
    ));
    assert_eq!(receiver.take_remainder(), b"$ ");
}

#[test]
fn failed_file_ignores_in_flight_data_and_continues() {
    let mut receiver = Machine::new(Handshake::Receive);
    receiver.start();
    receiver.receive(&[header(4, 0), packet(b"a\0", b'k')].concat());
    receiver.accept();
    receiver.receive(&[header(10, 0), packet(b"content", b'i')].concat());
    assert!(matches!(
        receiver.skip(Some("disk full".into())).last(),
        Some(Action::Send(_))
    ));
    let bytes = [
        packet(b"discard", b'h'),
        header(11, 14),
        header(4, 0),
        packet(b"b\0", b'k'),
    ]
    .concat();
    assert_eq!(
        receiver.receive(&bytes),
        vec![Action::Offer(FileInfo {
            name: "b".into(),
            size: None
        })]
    );
    receiver.accept();
    assert_eq!(
        receiver.receive(&[header(10, 0), packet(b"ok", b'h')].concat()),
        vec![Action::Write(b"ok".to_vec())]
    );
    receiver.written();
    receiver.receive(&header(11, 2));
    let actions = receiver.receive(&[header(8, 0), b"OO".to_vec()].concat());
    assert!(
        matches!(actions.last(), Some(Action::Finished { received: 1, skipped: 1, error: Some(error), .. }) if error == "disk full")
    );
}

#[test]
fn cancellation_while_choosing_files_and_resume_rejection() {
    let mut sender = Machine::new(Handshake::Send);
    sender.start();
    assert!(sender.receive(&[0x18; 3]).is_empty());
    assert!(matches!(
        sender.receive(&[0x18; 2]).last(),
        Some(Action::Finished {
            cancelled: true,
            ..
        })
    ));
    assert!(sender.cancel().is_empty());
    let mut sender = Machine::new(Handshake::Send);
    sender.start();
    sender.next_file(Some(FileInfo {
        name: "a".into(),
        size: None,
    }));
    assert!(
        matches!(sender.receive(&header(9, 1)).last(), Some(Action::Finished { error: Some(error), .. }) if error == "resume is not supported")
    );
    let mut sender = Machine::new(Handshake::Send);
    sender.start();
    let actions = sender.cancel();
    assert!(
        matches!(actions.first(), Some(Action::Send(bytes)) if bytes == &[vec![0x18; 8], vec![8; 10]].concat())
    );
}

#[test]
fn ordinary_text_and_invalid_handshake() {
    let mut sentinel = Sentinel::default();
    let mut terminal = Vec::new();
    for bytes in [b"hello *".as_slice(), b"*", b" world"] {
        assert_eq!(sentinel.feed(bytes, &mut terminal), None);
    }
    assert_eq!(terminal, b"hello ** world");
    terminal.clear();
    assert_eq!(sentinel.feed(b"***", &mut terminal), None);
    assert_eq!(terminal, b"***");
    assert_eq!(sentinel.feed(b"text", &mut terminal), None);
    assert_eq!(terminal, b"***text");
    terminal.clear();
    for bytes in [b"**\x18".as_slice(), b"x*", b"y"] {
        assert_eq!(sentinel.feed(bytes, &mut terminal), None);
    }
    assert_eq!(terminal, b"**\x18x*y");
    let mut invalid = header(0, 0);
    invalid[10] = b'f';
    terminal.clear();
    assert_eq!(sentinel.feed(&invalid, &mut terminal), None);
    assert_eq!(terminal, b"\r\x1b[2K");
}

#[test]
fn star_batch_64k_compacts_once_and_preserves_split_handshake() {
    let mut sentinel = Sentinel::default();
    let mut terminal = Vec::new();
    let stars = vec![b'*'; 64 * 1024];
    assert_eq!(sentinel.feed(&stars, &mut terminal), None);
    assert_eq!(terminal, stars);
    assert_eq!(sentinel.compactions, 1);
    let handshake = header(0, 0);
    assert_eq!(
        sentinel.feed(&handshake[2..], &mut terminal),
        Some(Handshake::Receive)
    );
    assert_eq!(terminal.len(), stars.len() + b"\r\x1b[2K".len());
}

#[test]
fn sender_moves_to_next_file_when_peer_skips() {
    let mut sender = Machine::new(Handshake::Send);
    sender.start();
    sender.next_file(Some(FileInfo {
        name: "a".into(),
        size: None,
    }));
    assert_eq!(
        sender.receive(&header(5, 0)),
        vec![Action::Skipped, Action::NextFile]
    );
    sender.next_file(None);
    assert!(matches!(
        sender.receive(&header(8, 0)).last(),
        Some(Action::Finished {
            skipped: 1,
            cancelled: false,
            error: None,
            ..
        })
    ));
}

#[test]
fn data_before_file_selection_fails_without_requesting_a_write() {
    let mut receiver = Machine::new(Handshake::Receive);
    receiver.start();
    let actions = receiver.receive(&[header(10, 0), packet(b"payload", b'h')].concat());
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Write(_)))
    );
    assert!(matches!(
        actions.last(),
        Some(Action::Finished { error: Some(_), .. })
    ));
}

#[test]
fn empty_file_accepts_flow_control_before_subpacket_end() {
    let mut receiver = Machine::new(Handshake::Receive);
    receiver.start();
    receiver.receive(&[header(4, 0), packet(b"empty\0", b'k')].concat());
    receiver.accept();
    let mut data_header = header(10, 0);
    data_header.pop();
    assert!(receiver.receive(&data_header).is_empty());
    assert_eq!(
        receiver.receive(&[vec![0x11], packet(b"", b'h'), header(11, 0)].concat()),
        vec![Action::Write(vec![])]
    );
    assert!(receiver.written().contains(&Action::FileDone));
    assert_eq!(
        receiver.receive(&header(11, 0)),
        vec![Action::Send(header(1, 0x23000000))]
    );
    assert!(matches!(
        receiver
            .receive(&[header(8, 0), b"OO".to_vec()].concat())
            .last(),
        Some(Action::Finished {
            received: 1,
            error: None,
            ..
        })
    ));
}

#[test]
fn local_cancel_filters_split_subpackets_echo_and_empty_crc_trailer() {
    let mut packet = packet(b"file bytes including \r\n and $ ", b'i');
    for width in [1, 3, 4096] {
        let mut sentinel = Sentinel::default();
        let mut receiver = Machine::new(Handshake::Receive);
        receiver.receive(&header(4, 0));
        receiver.receive(&crate::wire::packet(b"a\0", b'k'));
        receiver.accept();
        receiver.receive(&header(10, 0));
        receiver.receive(&packet[..4]);
        receiver.hand_off_cancelled_receive(&mut sentinel);
        receiver.cancel();
        assert!(receiver.take_remainder().is_empty());
        let pending = [
            &packet[4..],
            &packet,
            &[0x18; 10],
            &[8; 10],
            &[0x18, b'h', 0xe7, 0x06, b'k', 0x18, 0xd1],
            b"\x1b[32muser@host $ ",
        ]
        .concat();
        let mut terminal = Vec::new();
        for chunk in pending.chunks(width) {
            sentinel.feed(chunk, &mut terminal);
        }
        assert_eq!(terminal, b"\x1b[32muser@host $ ");
    }
    // 没有取消回声的对端也可以直接回到 shell，首条提示符不必带换行。
    let mut sentinel = Sentinel::default();
    sentinel.cancelled_receive(packet.drain(..4).collect(), Some(false));
    let mut terminal = Vec::new();
    sentinel.feed(b"first prompt$ ", &mut terminal);
    assert!(sentinel.poll_cancel_tail().is_empty());
    terminal.extend(sentinel.poll_cancel_tail());
    assert_eq!(terminal, b"first prompt$ ");
}

#[test]
fn local_cancel_filters_trailing_zeof_and_zfin_headers() {
    // 最后一个子包以 ZCRCE 结尾，随后才是 ZEOF。
    let packet = packet(b"last bytes", b'h');
    let mut eof = header(11, 10);
    assert_eq!(eof.pop(), Some(0x11));
    for fin in [false, true] {
        for width in [1, 3, 4096] {
            let mut sentinel = Sentinel::default();
            let mut receiver = Machine::new(Handshake::Receive);
            receiver.receive(&header(4, 0));
            receiver.receive(&crate::wire::packet(b"a\0", b'k'));
            receiver.accept();
            receiver.receive(&header(10, 0));
            receiver.receive(&packet[..4]);
            receiver.hand_off_cancelled_receive(&mut sentinel);
            receiver.cancel();
            // ZEOF 的 XON 单独晚到；ZFIN 后的 OO 则要原样交给终端。
            let mut terminal = Vec::new();
            for chunk in [&packet[4..], eof.as_slice()].concat().chunks(width) {
                sentinel.feed(chunk, &mut terminal);
            }
            sentinel.feed(&[0x11], &mut terminal);
            if fin {
                for chunk in header(8, 0).chunks(width) {
                    sentinel.feed(chunk, &mut terminal);
                }
            }
            let prompt: &[u8] = if fin {
                b"OOuser@host $ "
            } else {
                b"user@host $ "
            };
            for chunk in prompt.chunks(width) {
                sentinel.feed(chunk, &mut terminal);
            }
            terminal.extend(sentinel.poll_cancel_tail());
            terminal.extend(sentinel.poll_cancel_tail());
            assert_eq!(terminal, prompt, "fin={fin} width={width}");
        }
    }
}

#[test]
fn continuous_plain_output_after_cancel_is_released_without_waiting_for_silence() {
    let mut sentinel = Sentinel::default();
    sentinel.cancelled_receive(b"old".to_vec(), Some(false));
    assert!(!sentinel.cancel_tail_pending());
    let mut terminal = Vec::new();
    sentinel.feed(b"prompt$ ", &mut terminal);
    assert!(sentinel.cancel_tail_pending());
    terminal.extend(sentinel.poll_cancel_tail());
    assert!(terminal.is_empty());
    sentinel.feed(b"still printing", &mut terminal);
    terminal.extend(sentinel.poll_cancel_tail());
    sentinel.feed(b"!", &mut terminal);
    assert_eq!(terminal, b"prompt$ still printing!");
    assert!(!sentinel.cancel_tail_pending());
}

#[test]
fn sentinel_records_zrinit_capabilities_only() {
    let mut sentinel = Sentinel::default();
    let mut terminal = Vec::new();
    assert_eq!(
        sentinel.feed(&header(1, 0x2300_0000), &mut terminal),
        Some(Handshake::Send)
    );
    assert_eq!(sentinel.take_peer_init(), Some(0x2300_0000));
    assert_eq!(sentinel.take_peer_init(), None);

    assert_eq!(
        sentinel.feed(&header(0, 0), &mut terminal),
        Some(Handshake::Receive)
    );
    assert_eq!(sentinel.take_peer_init(), None);
}

#[test]
fn streaming_window_uses_crc32_subpackets_and_bounds_in_flight_bytes() {
    let mut sender = Machine::new(Handshake::Send);
    sender.set_peer_init(0x2300_0000);
    sender.start();
    sender.next_file(Some(FileInfo {
        name: "stream.bin".into(),
        size: Some(300_000),
    }));
    let actions = sender.receive(&header(9, 0));
    assert_eq!(actions, vec![Action::ReadBlock(16 * 1024)]);

    let mut sent = 0usize;
    let mut zdata_count = 0usize;
    let mut raw_stream = Vec::new();
    let payload: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
    let mut pending = VecDeque::from(actions);
    while let Some(action) = pending.pop_front() {
        match action {
            Action::ReadBlock(size) => {
                assert!(size <= 16 * 1024);
                let end = (sent + size).min(payload.len());
                let more = sender.read(&payload[sent..end]);
                sent = end;
                assert!(sent <= 256 * 1024);
                pending.extend(more);
            }
            Action::Send(bytes) => {
                if bytes.starts_with(b"*\x18C") {
                    zdata_count += 1;
                }
                raw_stream.extend_from_slice(&bytes);
            }
            other => panic!("unexpected action before ack: {other:?}"),
        }
    }
    assert_eq!(sent, 256 * 1024);
    assert_eq!(zdata_count, 1);

    // 解析首包 ZDATA + 子包确认 CRC32、ZCRCG/ZCRCQ 与未转义控制字符优化
    let mut buf = raw_stream;
    let Some(Frame::Header(10, 0, true)) = crate::wire::parse(&mut buf, None).unwrap() else {
        panic!("expected ZBIN32 ZDATA header");
    };
    let mut subpackets = 0usize;
    let mut ends = Vec::new();
    while !buf.is_empty() {
        let Some(Frame::Data(body, end)) = crate::wire::parse(&mut buf, Some(true)).unwrap() else {
            panic!("expected subpacket");
        };
        assert_eq!(body.len(), BLOCK_SIZE);
        subpackets += 1;
        ends.push(end);
    }
    assert_eq!(subpackets, 256);
    assert!(ends.contains(&b'i'));
    assert!(ends.contains(&b'j'));

    // 确认部分窗口后继续推进直至 EOF，先空 ZCRCE 再 ZEOF
    let actions = sender.receive(&header(3, 128 * 1024));
    assert_eq!(
        actions,
        vec![Action::Acked(128 * 1024), Action::ReadBlock(16 * 1024)]
    );
    let rest = sender.read(&payload[sent..]);
    assert!(matches!(
        rest.as_slice(),
        [Action::Send(_), Action::ReadBlock(_)]
    ));
    let eof_actions = sender.read(&[]);
    let [Action::Send(eof_bytes)] = eof_actions.as_slice() else {
        panic!("expected combined empty ZCRCE + ZEOF");
    };
    let mut eof_buf = eof_bytes.clone();
    assert_eq!(
        crate::wire::parse(&mut eof_buf, Some(true)).unwrap(),
        Some(Frame::Data(vec![], b'h'))
    );
    assert_eq!(
        crate::wire::parse(&mut eof_buf, None).unwrap(),
        Some(Frame::Header(11, payload.len() as u32, true))
    );
    assert!(eof_buf.is_empty());

    // State::Next 期间收到晚到的 ZACK 不报错，随后 ZRINIT 补齐 Acked 并触发完成
    assert!(sender.receive(&header(3, payload.len() as u32)).is_empty());
    let done = sender.receive(&header(1, 0x2300_0000));
    assert_eq!(
        done,
        vec![
            Action::Acked(payload.len() as u64),
            Action::FileDone,
            Action::NextFile
        ]
    );
}

#[test]
fn streaming_empty_file_and_control_escaping_and_fallback_behaviors() {
    // 0 字节文件在流式模式下直接发 ZBIN32 ZEOF，不发 ZDATA
    let mut sender = Machine::new(Handshake::Send);
    sender.set_peer_init(0x6300_0000);
    sender.start();
    sender.next_file(Some(FileInfo {
        name: "empty.bin".into(),
        size: Some(0),
    }));
    assert_eq!(
        sender.receive(&header(9, 0)),
        vec![Action::ReadBlock(16 * 1024)]
    );
    let eof_actions = sender.read(&[]);
    let [Action::Send(eof)] = eof_actions.as_slice() else {
        panic!("expected ZEOF");
    };
    let mut eof_buf = eof.clone();
    assert_eq!(
        crate::wire::parse(&mut eof_buf, None).unwrap(),
        Some(Frame::Header(11, 0, true))
    );
    assert!(eof_buf.is_empty());

    // 始终转义控制字节（0x00..=0x1f / 0x7f / 0xff 等），确保经过堡垒机等通道时不需 -e 也安全
    let mut encoded = Vec::new();
    crate::wire::append_packet(&[0x01, 0x18, 0x0d, 0x7f, 0xff], b'j', true, &mut encoded);
    assert_eq!(
        &encoded[..10],
        &[
            0x18,
            0x01 ^ 0x40,
            0x18,
            0x18 ^ 0x40,
            0x18,
            0x0d ^ 0x40,
            0x18,
            b'l',
            0x18,
            b'm'
        ]
    );

    // bufsize != 0（即使带 CANFC32）或缺少 CANFDX/CANOVIO 时退回停等模式且统一发 ZHEX ZEOF
    for init in [0x2300_0400, 0x2100_0000, 0x2200_0000] {
        let mut fallback = Machine::new(Handshake::Send);
        fallback.set_peer_init(init);
        fallback.start();
        fallback.next_file(Some(FileInfo {
            name: "slow.bin".into(),
            size: Some(10),
        }));
        assert_eq!(fallback.receive(&header(9, 0)), vec![Action::Read]);
        let frames = fallback.read(b"0123456789");
        assert_eq!(frames.len(), 2);
        assert_eq!(
            fallback.receive(&header(3, 10)),
            vec![Action::Acked(10), Action::Read]
        );
        let eof = fallback.read(&[]);
        let [Action::Send(eof_bytes)] = eof.as_slice() else {
            panic!("expected ZHEX ZEOF");
        };
        let mut eof_buf = eof_bytes.clone();
        assert_eq!(
            crate::wire::parse(&mut eof_buf, None).unwrap(),
            Some(Frame::Header(11, 10, false))
        );
    }

    // 越界 ZACK 失败
    let mut bad_ack = Machine::new(Handshake::Send);
    bad_ack.set_peer_init(0x2300_0000);
    bad_ack.start();
    bad_ack.next_file(Some(FileInfo {
        name: "bad.bin".into(),
        size: Some(10),
    }));
    bad_ack.receive(&header(9, 0));
    bad_ack.read(b"0123456789");
    assert!(matches!(
        bad_ack.receive(&header(3, 11)).last(),
        Some(Action::Finished {
            error: Some(error),
            ..
        }) if error == "unexpected acknowledgement"
    ));
}

#[test]
fn streaming_crc16_without_canfc32_and_exact_window_and_regressing_ack() {
    // 1. 支持 CANFDX|CANOVIO 但不支持 CANFC32（0x0300_0000）：使用 ZHEX ZDATA + CRC16 子包 + ZHEX ZEOF
    let payload: Vec<u8> = (0..5000).map(|i| (i * 3) as u8).collect();
    let mut sender = Machine::new(Handshake::Send);
    sender.set_peer_init(0x0300_0000);
    sender.start();
    sender.next_file(Some(FileInfo {
        name: "crc16.bin".into(),
        size: Some(payload.len() as u64),
    }));
    let mut actions: VecDeque<_> = sender.receive(&header(9, 0)).into();
    let mut wire_bytes = Vec::new();
    let mut offset = 0usize;
    while let Some(action) = actions.pop_front() {
        match action {
            Action::ReadBlock(size) => {
                let end = (offset + size).min(payload.len());
                let more = sender.read(&payload[offset..end]);
                offset = end;
                actions.extend(more);
            }
            Action::Send(bytes) => wire_bytes.extend_from_slice(&bytes),
            other => panic!("unexpected action: {other:?}"),
        }
    }
    let mut parsed = wire_bytes.clone();
    assert_eq!(
        crate::wire::parse(&mut parsed, None).unwrap(),
        Some(Frame::Header(10, 0, false))
    );
    let mut decoded = Vec::new();
    loop {
        match crate::wire::parse(&mut parsed, Some(false)).unwrap() {
            Some(Frame::Data(chunk, end)) => {
                decoded.extend_from_slice(&chunk);
                if end == b'h' {
                    break;
                }
            }
            other => panic!("unexpected subpacket: {other:?}"),
        }
    }
    assert_eq!(decoded, payload);
    assert_eq!(
        crate::wire::parse(&mut parsed, None).unwrap(),
        Some(Frame::Header(11, payload.len() as u32, false))
    );
    assert!(parsed.is_empty());

    // 2. 文件大小恰好等于 256 KiB 滑动窗口：发满窗口后暂停，收到 ZACK 后读 EOF 正常收尾
    let exact_len = 256 * 1024;
    let exact_payload = vec![0x42u8; exact_len];
    let mut exact = Machine::new(Handshake::Send);
    exact.set_peer_init(0x2300_0000);
    exact.start();
    exact.next_file(Some(FileInfo {
        name: "exact.bin".into(),
        size: Some(exact_len as u64),
    }));
    let mut q: VecDeque<_> = exact.receive(&header(9, 0)).into();
    let mut pos = 0usize;
    while let Some(action) = q.pop_front() {
        if let Action::ReadBlock(size) = action {
            let end = (pos + size).min(exact_len);
            let more = exact.read(&exact_payload[pos..end]);
            pos = end;
            q.extend(more);
        }
    }
    assert_eq!(pos, exact_len);
    let resumed = exact.receive(&header(3, exact_len as u32));
    assert_eq!(
        resumed,
        vec![
            Action::Acked(exact_len as u64),
            Action::ReadBlock(16 * 1024)
        ]
    );
    let eof = exact.read(&[]);
    assert!(matches!(eof.as_slice(), [Action::Send(_)]));
    assert_eq!(
        exact.receive(&header(1, 0x2300_0000)),
        vec![Action::FileDone, Action::NextFile]
    );

    // 3. 流式模式下 ZACK 倒退报错 unexpected acknowledgement
    let mut regress = Machine::new(Handshake::Send);
    regress.set_peer_init(0x2300_0000);
    regress.start();
    regress.next_file(Some(FileInfo {
        name: "regress.bin".into(),
        size: Some(65536),
    }));
    regress.receive(&header(9, 0));
    regress.read(&vec![1u8; 16 * 1024]);
    regress.read(&vec![2u8; 16 * 1024]);
    assert_eq!(
        regress.receive(&header(3, 32 * 1024)),
        vec![Action::Acked(32 * 1024)]
    );
    assert!(matches!(
        regress.receive(&header(3, 16 * 1024)).last(),
        Some(Action::Finished {
            error: Some(error),
            ..
        }) if error == "unexpected acknowledgement"
    ));
}
