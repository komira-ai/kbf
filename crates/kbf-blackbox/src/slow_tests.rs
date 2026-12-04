use super::*;
use crate::fail::Fail;
use kbf_proto::reapi::Digest;

#[test]
fn a_framed_message_is_read_back_whole() {
    let message = Digest {
        hash: "ab".to_owned(),
        size_bytes: 3,
    };
    let mut both = BytesMut::new();
    both.extend_from_slice(&framed(&message));
    both.extend_from_slice(&framed(&Digest::default()));
    let read = messages(both.freeze(), "two").expect("two messages");
    assert_eq!(read.len(), 2);
    assert_eq!(
        read[0],
        Bytes::from(prost::Message::encode_to_vec(&message))
    );
    assert!(read[1].is_empty());
}

#[test]
fn a_broken_message_is_refused_saying_how() {
    assert_eq!(
        messages(Bytes::from_static(&[0, 0, 0]), "short"),
        Err(Fail::new("short: a part of a message prefix"))
    );
    assert_eq!(
        messages(Bytes::from_static(&[1, 0, 0, 0, 0]), "packed"),
        Err(Fail::new("packed: the compression flag: got 1, want 0"))
    );
    assert_eq!(
        messages(Bytes::from_static(&[0, 0, 0, 0, 9, 1]), "cut"),
        Err(Fail::new("cut: a part of a message"))
    );
}
