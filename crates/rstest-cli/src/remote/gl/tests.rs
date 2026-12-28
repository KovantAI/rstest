use std::io::Write as _;

use super::*;

/// A zip archive: the first entry stored, the rest deflated.
pub(crate) fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let (mut out, mut dir) = (Vec::new(), Vec::new());
    for (i, (name, data)) in files.iter().enumerate() {
        let packed = if i == 0 {
            data.to_vec()
        } else {
            let mut e = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        };
        let at = out.len() as u32;
        // Version, flags, method, time, date; then crc and the sizes.
        let mut head = vec![20, 0, 0, 0, if i == 0 { 0 } else { 8 }, 0, 0, 0, 0, 0];
        head.extend(0u32.to_le_bytes());
        head.extend((packed.len() as u32).to_le_bytes());
        head.extend((data.len() as u32).to_le_bytes());
        head.extend((name.len() as u16).to_le_bytes());
        out.extend(b"PK\x03\x04");
        out.extend(&head);
        out.extend([2, 0]); // a local-only extra field
        out.extend(name.as_bytes());
        out.extend([0, 0]);
        out.extend(packed);
        dir.extend(b"PK\x01\x02\x14\x00");
        dir.extend(&head);
        dir.extend([0; 12]);
        dir.extend(at.to_le_bytes());
        dir.extend(name.as_bytes());
    }
    let (at, n) = (out.len() as u32, files.len() as u16);
    out.extend(&dir);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend(n.to_le_bytes());
    out.extend(n.to_le_bytes());
    out.extend((dir.len() as u32).to_le_bytes());
    out.extend(at.to_le_bytes());
    out.extend([0, 0]);
    out
}

#[test]
fn unzip_keeps_only_segments_by_file_name() {
    let z = zip(&[
        ("seg-stored.json", b"{}"),
        ("rcache/segments/seg-a.json", b"{\"a\": 1}"),
        ("../../seg-up.json", b"up"),
        ("..\\seg-win.json", b"win"),
        ("x/seg-c:evil.json", b"no"),
        ("rcache/base.json", b"no"),
        ("x/seg-/", b""),
    ]);
    let got = unzip_segments(&z).unwrap();
    let got: Vec<(&str, &[u8])> = got.iter().map(|(n, b)| (n.as_str(), &b[..])).collect();
    assert_eq!(
        got,
        [
            ("seg-stored.json", &b"{}"[..]),
            ("seg-a.json", b"{\"a\": 1}"),
            ("seg-up.json", b"up"),
            ("seg-win.json", b"win"),
        ]
    );
}

#[test]
fn a_damaged_archive_is_an_error_not_a_panic() {
    let z = zip(&[("a", b"x"), ("seg-a.json", b"hello hello hello")]);
    assert!(unzip_segments(b"").is_err());
    assert!(unzip_segments(b"<html>").is_err());
    // The last two bytes are the (unread) archive comment's length.
    for cut in 0..z.len() - 2 {
        assert!(unzip_segments(&z[..cut]).is_err(), "cut at {cut}");
    }
    for i in 0..z.len() {
        let mut bad = z.clone();
        bad[i] ^= 0xff;
        let _ = unzip_segments(&bad);
    }
}
