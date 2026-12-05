use super::*;
use kbf_proto::google::rpc::PreconditionFailure;
use kbf_proto::google::rpc::precondition_failure::Violation;

/// A refusal of `code` whose details carry these violations (type, subject) under `type_url`.
fn refusal(code: Code, type_url: &str, violations: &[(&str, &str)]) -> Status {
    let failure = PreconditionFailure {
        violations: violations
            .iter()
            .map(|(kind, subject)| Violation {
                r#type: (*kind).to_owned(),
                subject: (*subject).to_owned(),
                description: String::new(),
            })
            .collect(),
    };
    let rich = kbf_proto::google::rpc::Status {
        code: code as i32,
        message: "refused".to_owned(),
        details: vec![prost_types_any(type_url, failure.encode_to_vec())],
    };
    Status::with_details(code, "refused", rich.encode_to_vec().into())
}

fn prost_types_any(type_url: &str, value: Vec<u8>) -> prost_types::Any {
    prost_types::Any {
        type_url: type_url.to_owned(),
        value,
    }
}

const FAILURE: &str = "type.googleapis.com/google.rpc.PreconditionFailure";

#[test]
fn a_blob_is_named_by_its_sha256_and_size() {
    let blob = Blob::raw(b"abc".to_vec());
    assert_eq!(
        blob.name(),
        "blobs/ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad/3"
    );
    assert_eq!(Blob::of(&Command::default()).data, Vec::<u8>::new());
    assert_eq!(pattern(3, 1), vec![1, 0, 3]);
    assert_ne!(pattern(300, 1), pattern(300, 2));
}

#[test]
fn an_action_names_its_command_root_and_inputs_and_comes_last() {
    let inputs = vec![Blob::raw(b"one".to_vec()), Blob::raw(b"two".to_vec())];
    let built = action("run", inputs.clone());
    assert_eq!(built.blobs.len(), 5);
    assert_eq!(built.blobs[..2], inputs[..]);
    assert_eq!(built.blobs.last(), Some(&built.action));
    let decoded = Action::decode(built.action.data.as_slice()).expect("an action");
    assert_eq!(
        decoded.input_root_digest,
        Some(built.blobs[2].digest.clone())
    );
    assert_eq!(decoded.command_digest, Some(built.blobs[3].digest.clone()));
    let root = Directory::decode(built.blobs[2].data.as_slice()).expect("a directory");
    let names: Vec<&str> = root.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["in-0", "in-1"]);
}

#[test]
fn a_write_is_cut_into_messages_and_the_last_finishes_it() {
    let blob = Blob::raw(vec![7; CHUNK * 2 + 1]);
    let messages = writes(&blob);
    let offsets: Vec<i64> = messages.iter().map(|m| m.write_offset).collect();
    assert_eq!(offsets, [0, CHUNK as i64, 2 * CHUNK as i64]);
    let finished: Vec<bool> = messages.iter().map(|m| m.finish_write).collect();
    assert_eq!(finished, [false, false, true]);
    assert_eq!(
        messages[0].resource_name,
        format!("main/uploads/kbf-blackbox/{}", blob.name())
    );
    assert_eq!(messages[1].resource_name, "");
    assert!(writes(&Blob::raw(Vec::new())).is_empty());
}

#[test]
fn a_refusal_naming_missing_blobs_is_told_from_others() {
    let named = refusal(
        Code::FailedPrecondition,
        FAILURE,
        &[
            ("MISSING", "blobs/aa/1"),
            ("OTHER", "x"),
            ("MISSING", "blobs/bb/2"),
        ],
    );
    let Executed::Missing(blobs) = judge(named) else {
        panic!("not MISSING");
    };
    assert_eq!(blobs, ["blobs/aa/1", "blobs/bb/2"]);
    for status in [
        refusal(Code::Unavailable, FAILURE, &[("MISSING", "blobs/aa/1")]),
        refusal(
            Code::FailedPrecondition,
            "type.googleapis.com/google.rpc.Other",
            &[("MISSING", "blobs/aa/1")],
        ),
        refusal(Code::FailedPrecondition, FAILURE, &[]),
        Status::with_details(Code::FailedPrecondition, "garbled", vec![0xff, 0xff].into()),
    ] {
        let code = status.code();
        let Executed::Refused(kept) = judge(status) else {
            panic!("judged MISSING");
        };
        assert_eq!(kept.code(), code);
    }
}

/// A decoder that is never given a byte: a stream over an empty body ends before it decodes.
struct NoMessage;

impl tonic::codec::Decoder for NoMessage {
    type Item = Operation;
    type Error = Status;

    fn decode(&mut self, _: &mut tonic::codec::DecodeBuf<'_>) -> Result<Option<Operation>, Status> {
        Ok(None)
    }
}

#[tokio::test]
async fn only_a_taken_execute_gives_its_stream() {
    let stream = Streaming::new_empty(NoMessage, http_body_util::Empty::<bytes::Bytes>::new());
    let mut given = taken(Executed::Taken(Box::new(stream)), "after").expect("the stream");
    assert!(matches!(given.message().await, Ok(None)));
    assert_eq!(
        taken(Executed::Missing(vec!["blobs/aa/1".to_owned()]), "after").map(drop),
        Err(Fail::new(
            "after: Execute was refused MISSING for [\"blobs/aa/1\"]"
        ))
    );
    assert_eq!(
        taken(Executed::Refused(Status::unavailable("busy")), "after").map(drop),
        Err(Fail::new("after: Execute was refused Unavailable: busy"))
    );
}

#[test]
fn a_done_operation_gives_its_response() {
    let answered = ExecuteResponse {
        status: Some(kbf_proto::google::rpc::Status {
            code: Code::Unavailable as i32,
            ..Default::default()
        }),
        ..Default::default()
    };
    let done = Operation {
        name: "op".to_owned(),
        done: true,
        result: Some(operation::Result::Response(prost_types::Any {
            type_url: "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse"
                .to_owned(),
            value: answered.encode_to_vec(),
        })),
        ..Default::default()
    };
    assert_eq!(response(&done), Ok(answered));
    let bare = Operation::default();
    assert_eq!(
        response(&bare),
        Err(Fail::new(format!(
            "a done operation with no response: {bare:?}"
        )))
    );
    let garbled = Operation {
        result: Some(operation::Result::Response(prost_types::Any {
            type_url: String::new(),
            value: vec![0xff],
        })),
        ..Default::default()
    };
    let why = response(&garbled).expect_err("not an ExecuteResponse").0;
    assert!(
        why.starts_with("the operation's ExecuteResponse: "),
        "{why}"
    );
}

#[test]
fn the_first_answer_of_an_execute_is_an_update_or_a_refusal() {
    assert!(super::refusal(Ok(Some(Operation::default()))).is_none());
    let ended = super::refusal(Ok(None)).expect("a refusal");
    assert_eq!(ended.refused_code(), Some(Code::Unknown));
    let unavailable = super::refusal(Err(Status::unavailable("store"))).expect("a refusal");
    assert_eq!(unavailable.refused_code(), Some(Code::Unavailable));
    let missing = super::refusal(Err(refusal(
        Code::FailedPrecondition,
        FAILURE,
        &[("MISSING", "blobs/ab/1")],
    )))
    .expect("a refusal");
    assert!(matches!(&missing, Executed::Missing(named) if named == &["blobs/ab/1"]));
    assert_eq!(missing.refused_code(), None);
}

#[test]
fn an_unavailable_execute_is_asked_again_and_another_refusal_fails() {
    let again = taken_unless_unavailable(
        Executed::Refused(Status::unavailable("a store call within its error")),
        "an Execute",
    );
    assert!(matches!(again, Ok(None)));
    let refused = taken_unless_unavailable(
        Executed::Missing(vec!["blobs/ab/1".to_owned()]),
        "an Execute",
    )
    .expect_err("refused MISSING");
    assert_eq!(
        refused,
        Fail::new("an Execute: Execute was refused MISSING for [\"blobs/ab/1\"]")
    );
    let other =
        taken_unless_unavailable(Executed::Refused(Status::internal("broken")), "an Execute")
            .expect_err("refused INTERNAL");
    assert_eq!(
        other,
        Fail::new("an Execute: Execute was refused Internal: broken")
    );
}
