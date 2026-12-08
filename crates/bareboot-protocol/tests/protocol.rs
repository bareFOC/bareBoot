use bareboot_protocol::*;

#[test]
fn crc_matches_c_implementation() {
    assert_eq!(crc16_ccitt(&[0x11, 0x00]), 0x7cf1);
    assert_eq!(crc16_ccitt(&[0x11, 0x02, 0xaa, 0xbb, 0xcc, 0xdd]), 0xeb76);
}

#[test]
fn katapult_wire_compat_nack_and_command_error_bytes() {
    // Exact bytes from ref/katapult/protocol.md (reference only, not vendored).
    // NACK: <0x01><0x88><0xf1><0x00><0x68><0x95><0x99><0x03>
    let mut buf = [0u8; 16];
    let n = encode_frame(responses::NACK, &[], &mut buf).unwrap();
    assert_eq!(&buf[..n], &[0x01, 0x88, 0xf1, 0x00, 0x68, 0x95, 0x99, 0x03]);
    // COMMAND_ERROR: <0x01><0x88><0xf2><0x00><0x00><0xbf><0x99><0x03>
    let n = encode_frame(responses::COMMAND_ERROR, &[], &mut buf).unwrap();
    assert_eq!(&buf[..n], &[0x01, 0x88, 0xf2, 0x00, 0x00, 0xbf, 0x99, 0x03]);
    // NOTE: protocol.md's BUSY (0xf3) example reuses 0xf2's CRC bytes (0x00 0xbf)
    // verbatim — a doc copy-paste; the real CRC16-CCITT of [0xf3,0x00] is 0xa6d8,
    // which bareboot computes correctly. Not asserted here to avoid encoding the
    // doc's typo.
}

#[test]
fn frame_roundtrip() {
    let payload = [0xde, 0xad, 0xbe, 0xef];
    let mut buf = [0u8; 64];
    let len = encode_frame(commands::RX_BLOCK, &payload, &mut buf).unwrap();
    let parsed = scan(&buf[..len]);
    match parsed {
        FrameParse::Complete { frame_len, command, word_count, payload_offset } => {
            assert_eq!(frame_len, len);
            assert_eq!(command, commands::RX_BLOCK);
            assert_eq!(word_count, 1);
            assert_eq!(&buf[payload_offset..payload_offset + 4], &payload);
        }
        other => panic!("unexpected parse result: {other:?}"),
    }
}

#[test]
fn truncated_frame_needs_more() {
    let payload = [0xde, 0xad, 0xbe, 0xef];
    let mut buf = [0u8; 64];
    let len = encode_frame(commands::RX_BLOCK, &payload, &mut buf).unwrap();
    let parsed = scan(&buf[..len - 1]);
    assert_eq!(parsed, FrameParse::NeedMore);
}

#[test]
fn bad_crc_is_invalid() {
    let payload = [0xde, 0xad, 0xbe, 0xef];
    let mut buf = [0u8; 64];
    let len = encode_frame(commands::RX_BLOCK, &payload, &mut buf).unwrap();
    buf[4] ^= 0xff;
    let parsed = scan(&buf[..len]);
    assert!(matches!(parsed, FrameParse::Invalid { .. }));
}

#[test]
fn test_ccc_and_entry_contracts() {
    assert_eq!(I2C_CMD_ENTER_BOOTLOADER, 0xF0);
    assert_eq!(I3C_BROADCAST_ADDR, 0x7E);
    assert_eq!(CCC_BCAST_ENTDAA, 0x07);
    assert_eq!(CCC_BCAST_RSTACT, 0x2A);
    assert_eq!(CCC_DIRECT_RSTACT, 0x9A);
    assert_eq!(CCC_DIRECT_SETDASA, 0x87);
    assert_eq!(RSTACT_DEF_TGT_RESET, 0x02);
}

#[test]
fn test_constants_and_crc32() {
    assert_eq!(REQUEST_CANBOOT, 0x5984_E3FA_6CA1_589B);
    assert_eq!(REQUEST_APP, 0x4649_5348_4150_5031);
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0x0000_0000);
}

#[test]
fn test_fasthash64_and_uuid() {
    let uid = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x11, 0x22, 0x33, 0x44];
    let hash = fasthash64(&uid, KATAPULT_UUID_SEED);
    assert_ne!(hash, 0);

    let uuid = katapult_can_uuid(&uid);
    let hash_bytes = hash.to_le_bytes();
    assert_eq!(&uuid[..], &hash_bytes[..6]);
}

#[test]
fn test_fallback_address() {
    let uid1 = [0x00112233, 0x44556677, 0x8899AABB];
    let addr1 = fallback_address(&uid1);
    assert!((0x10..=0x4F).contains(&addr1));

    let uid2 = [0xFFFFFFFF, 0x00000000, 0x00000000];
    let addr2 = fallback_address(&uid2);
    assert_eq!(addr2, 0x10 + (0x3F & 0xFF));

    let uid_zero = [0, 0, 0];
    assert_eq!(fallback_address(&uid_zero), 0x10);
}

#[test]
fn test_uart_multibus_mailbox_session_baud() {
    // Task 1.2: BUS_TYPE_UART_MULTIBUS = 5, session baud over reserved[0]
    // (CRC-covered), round-trips through to_bytes/from_bytes.
    assert_eq!(SoftResetMailbox::BUS_TYPE_UART_MULTIBUS, 5);
    let mb = SoftResetMailbox::new_uart_multibus(REQUEST_APP, 0x30, 1_000_000);
    assert_eq!(mb.bus_type, SoftResetMailbox::BUS_TYPE_UART_MULTIBUS);
    assert_eq!(mb.dynamic_node_id, 0x30);
    assert_eq!(mb.session_baud(), 1_000_000);
    assert!(mb.is_valid());

    let decoded = SoftResetMailbox::from_bytes(&mb.to_bytes());
    assert_eq!(decoded, mb);
    assert_eq!(decoded.session_baud(), 1_000_000);

    // reserved[0] is inside the CRC32 payload: flipping its low byte (offset
    // 16 in the 32-byte image) must invalidate the mailbox.
    let mut corrupted = mb.to_bytes();
    corrupted[16] ^= 0xFF;
    assert!(!SoftResetMailbox::from_bytes(&corrupted).is_valid());

    // set_session_baud refreshes the CRC so the new value validates.
    let mut mb2 = mb.with_session_baud(115_200);
    mb2.set_session_baud(2_000_000);
    assert_eq!(mb2.session_baud(), 2_000_000);
    assert!(mb2.is_valid());
}

#[test]
fn test_soft_reset_mailbox_lifecycle() {
    assert_eq!(core::mem::size_of::<SoftResetMailbox>(), 32);

    let mb = SoftResetMailbox::new(REQUEST_CANBOOT, 0x42, SoftResetMailbox::BUS_TYPE_I3C);
    assert_eq!(mb.dynamic_node_id, 0x42);
    assert_eq!(mb.bus_type, SoftResetMailbox::BUS_TYPE_I3C);
    assert!(mb.is_valid());

    let bytes = mb.to_bytes();
    assert_eq!(bytes.len(), 32);

    let decoded = SoftResetMailbox::from_bytes(&bytes);
    assert_eq!(decoded, mb);
    assert!(decoded.is_valid());

    // Corrupted payload fails CRC validation
    let mut corrupted = bytes;
    corrupted[8] ^= 0xFF; // corrupt dynamic_node_id
    let bad_mb = SoftResetMailbox::from_bytes(&corrupted);
    assert!(!bad_mb.is_valid());

    // Invalid magic fails validation even with matching CRC
    let mut bad_magic_mb = mb;
    bad_magic_mb.magic = 0x1234_5678_9ABC_DEF0;
    bad_magic_mb.crc32 = bad_magic_mb.compute_crc32();
    assert!(!bad_magic_mb.is_valid());
}
