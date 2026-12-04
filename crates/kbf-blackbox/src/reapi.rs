//! The REAPI calls a case makes of the frontend, as a build client makes them: blobs uploaded
//! (`BatchUpdateBlobs`, a ByteStream write), asked after (`FindMissingBlobs`), read back (a
//! ByteStream read), and an action executed. An Execute is judged by what the frontend answers
//! first: the operation taken, a refusal that names the blobs it found missing
//! (`FAILED_PRECONDITION` with `MISSING` violations), or another refusal.

use std::net::SocketAddr;

use kbf_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use kbf_proto::google::bytestream::{ReadRequest, WriteRequest};
use kbf_proto::google::longrunning::{Operation, operation};
use kbf_proto::reapi::content_addressable_storage_client::ContentAddressableStorageClient;
use kbf_proto::reapi::execution_client::ExecutionClient;
use kbf_proto::reapi::{
    Action, BatchUpdateBlobsRequest, Command, Digest, Directory, ExecuteRequest, ExecuteResponse,
    FileNode, FindMissingBlobsRequest, batch_update_blobs_request,
};
use prost::Message as _;
use sha2::Digest as _;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Status, Streaming};

use crate::fail::{Ctx as _, Fail, Outcome, check_eq};
use crate::wait::PROMPT;

/// The instance every call names.
const INSTANCE: &str = "main";

/// The most bytes of one ByteStream message, and of a message the client takes.
const CHUNK: usize = 1 << 20;
const MAX_MESSAGE: usize = 64 << 20;

/// A blob and its digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub data: Vec<u8>,
    pub digest: Digest,
}

impl Blob {
    /// The blob of the encoded `message`.
    #[must_use]
    pub fn of(message: &impl prost::Message) -> Self {
        Self::raw(message.encode_to_vec())
    }

    /// The blob of `data`.
    #[must_use]
    pub fn raw(data: Vec<u8>) -> Self {
        let digest = Digest {
            hash: hex::encode(sha2::Sha256::digest(&data)),
            size_bytes: i64::try_from(data.len()).unwrap_or(i64::MAX),
        };
        Self { data, digest }
    }

    /// The name a refusal or a ByteStream read gives it: `blobs/<hash>/<size>`.
    #[must_use]
    pub fn name(&self) -> String {
        format!("blobs/{}/{}", self.digest.hash, self.digest.size_bytes)
    }
}

/// `size` bytes, different for each `seed`.
#[must_use]
pub fn pattern(size: usize, seed: u8) -> Vec<u8> {
    (0..size)
        .map(|i| u8::try_from(i % 251).unwrap_or(0) ^ seed)
        .collect()
}

/// An action and every blob it names: its command, its input root and the input files.
#[derive(Debug, Clone)]
pub struct Built {
    pub action: Blob,
    /// Every blob of the action, the action's own last.
    pub blobs: Vec<Blob>,
}

/// The action that runs `argv` on the input files `inputs` (named `in-0`, `in-1`, ...).
#[must_use]
pub fn action(argv: &str, inputs: Vec<Blob>) -> Built {
    let root = Blob::of(&Directory {
        files: inputs
            .iter()
            .enumerate()
            .map(|(i, input)| FileNode {
                name: format!("in-{i}"),
                digest: Some(input.digest.clone()),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
    let command = Blob::of(&Command {
        arguments: vec![argv.to_owned()],
        ..Default::default()
    });
    let action = Blob::of(&Action {
        command_digest: Some(command.digest.clone()),
        input_root_digest: Some(root.digest.clone()),
        ..Default::default()
    });
    let mut blobs = inputs;
    blobs.extend([root, command, action.clone()]);
    Built { action, blobs }
}

/// What the frontend answered an Execute.
#[derive(Debug)]
pub enum Executed {
    /// The operation was taken: its first update came.
    Taken(Box<Streaming<Operation>>),
    /// Refused `FAILED_PRECONDITION`, naming these blobs `MISSING` (`blobs/<hash>/<size>`).
    Missing(Vec<String>),
    /// Refused otherwise.
    Refused(Status),
}

/// A REAPI client of the frontend.
#[derive(Debug, Clone)]
pub struct Client {
    channel: Channel,
}

impl Client {
    /// A client of the REAPI listener at `reapi`.
    ///
    /// # Errors
    /// The listener could not be reached.
    pub async fn connect(reapi: SocketAddr) -> Outcome<Self> {
        let channel = Endpoint::from_shared(format!("http://{reapi}"))
            .ctx("the REAPI endpoint")?
            .connect()
            .await
            .ctx("connect to the REAPI listener")?;
        Ok(Self { channel })
    }

    /// Uploads `blobs` in one `BatchUpdateBlobs`.
    ///
    /// # Errors
    /// The call or the upload of a blob was refused.
    pub async fn upload(&self, blobs: &[Blob]) -> Outcome {
        let request = BatchUpdateBlobsRequest {
            instance_name: INSTANCE.to_owned(),
            requests: blobs
                .iter()
                .map(|b| batch_update_blobs_request::Request {
                    digest: Some(b.digest.clone()),
                    data: b.data.clone(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let answer = ContentAddressableStorageClient::new(self.channel.clone())
            .batch_update_blobs(request)
            .await
            .ctx("BatchUpdateBlobs")?
            .into_inner();
        let codes: Vec<i32> = answer
            .responses
            .iter()
            .map(|r| r.status.as_ref().map_or(0, |s| s.code))
            .collect();
        check_eq(
            &codes,
            &vec![0; blobs.len()],
            "BatchUpdateBlobs: the blobs' codes",
        )
    }

    /// The blobs of `blobs` the frontend says it lacks, by name (`blobs/<hash>/<size>`), in
    /// the order asked.
    ///
    /// # Errors
    /// The call was refused.
    pub async fn missing(&self, blobs: &[Blob]) -> Outcome<Vec<String>> {
        let answer = ContentAddressableStorageClient::new(self.channel.clone())
            .find_missing_blobs(FindMissingBlobsRequest {
                instance_name: INSTANCE.to_owned(),
                blob_digests: blobs.iter().map(|b| b.digest.clone()).collect(),
                ..Default::default()
            })
            .await
            .ctx("FindMissingBlobs")?
            .into_inner();
        let lacked: Vec<&Digest> = answer.missing_blob_digests.iter().collect();
        Ok(blobs
            .iter()
            .filter(|b| lacked.contains(&&b.digest))
            .map(Blob::name)
            .collect())
    }

    /// Writes `blob` with a ByteStream write of [`CHUNK`]-byte messages, and gives the
    /// frontend's answer.
    pub async fn write(&self, blob: &Blob) -> Result<(), Status> {
        let messages = writes(blob);
        ByteStreamClient::new(self.channel.clone())
            .write(futures::stream::iter(messages))
            .await
            .map(drop)
    }

    /// Writes the first `sent` messages of `blob`, the rest never: a client that stops in the
    /// middle of an upload, whose call is dropped once `cut` is ready.
    pub async fn write_cut(&self, blob: &Blob, sent: usize, cut: impl Future<Output = ()>) {
        let mut messages = writes(blob);
        messages.truncate(sent);
        let stream =
            futures::StreamExt::chain(futures::stream::iter(messages), futures::stream::pending());
        let mut client = ByteStreamClient::new(self.channel.clone());
        tokio::select! {
            _ = client.write(stream) => {}
            () = cut => {}
        }
    }

    /// The bytes of `blob`, read with a ByteStream read.
    ///
    /// # Errors
    /// The read was refused or broke off.
    pub async fn read(&self, blob: &Blob) -> Outcome<Vec<u8>> {
        let mut answer = ByteStreamClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_MESSAGE)
            .read(ReadRequest {
                resource_name: format!("{INSTANCE}/{}", blob.name()),
                read_offset: 0,
                read_limit: 0,
            })
            .await
            .ctx("ByteStream Read")?
            .into_inner();
        let mut data = Vec::new();
        while let Some(message) = answer.message().await.ctx("ByteStream Read")? {
            data.extend_from_slice(&message.data);
        }
        Ok(data)
    }

    /// Executes `action`, and judges the frontend's first answer.
    ///
    /// # Errors
    /// No first answer within the hang guard.
    pub async fn execute(&self, action: &Blob) -> Outcome<Executed> {
        let called = ExecutionClient::new(self.channel.clone())
            .execute(ExecuteRequest {
                instance_name: INSTANCE.to_owned(),
                action_digest: Some(action.digest.clone()),
                ..Default::default()
            })
            .await;
        let mut stream = match called {
            Ok(stream) => stream.into_inner(),
            Err(status) => return Ok(judge(status)),
        };
        let first = tokio::time::timeout(PROMPT, stream.message())
            .await
            .ctx("the first answer to Execute")?;
        Ok(refusal(first).unwrap_or_else(|| Executed::Taken(Box::new(stream))))
    }
}

/// What the first answer to an Execute says when it is not an update: `None` for an update
/// (the operation was taken).
fn refusal(first: Result<Option<Operation>, Status>) -> Option<Executed> {
    match first {
        Ok(Some(_)) => None,
        Ok(None) => Some(Executed::Refused(Status::unknown(
            "Execute ended with no update",
        ))),
        Err(status) => Some(judge(status)),
    }
}

impl Executed {
    /// The code of a refusal other than `MISSING`; `None` for a taken Execute or one refused
    /// `MISSING`.
    #[must_use]
    pub fn refused_code(&self) -> Option<Code> {
        match self {
            Self::Refused(status) => Some(status.code()),
            _ => None,
        }
    }
}

/// The messages of a ByteStream write of `blob`, the last finishing it.
fn writes(blob: &Blob) -> Vec<WriteRequest> {
    let name = format!("{INSTANCE}/uploads/kbf-blackbox/{}", blob.name());
    let mut messages: Vec<WriteRequest> = blob
        .data
        .chunks(CHUNK)
        .enumerate()
        .map(|(at, chunk)| WriteRequest {
            resource_name: if at == 0 { name.clone() } else { String::new() },
            write_offset: i64::try_from(at * CHUNK).unwrap_or(i64::MAX),
            finish_write: false,
            data: chunk.to_vec(),
        })
        .collect();
    if let Some(last) = messages.last_mut() {
        last.finish_write = true;
    }
    messages
}

/// What a refusal is: [`Executed::Missing`] when it names blobs `MISSING`.
#[must_use]
pub fn judge(status: Status) -> Executed {
    let named = missing_named(&status);
    if status.code() == Code::FailedPrecondition && !named.is_empty() {
        Executed::Missing(named)
    } else {
        Executed::Refused(status)
    }
}

/// The subjects of the `MISSING` violations a refusal's details carry.
fn missing_named(status: &Status) -> Vec<String> {
    let Ok(rich) = kbf_proto::google::rpc::Status::decode(status.details()) else {
        return Vec::new();
    };
    rich.details
        .iter()
        .filter(|any| any.type_url.ends_with("google.rpc.PreconditionFailure"))
        .filter_map(|any| {
            kbf_proto::google::rpc::PreconditionFailure::decode(any.value.as_slice()).ok()
        })
        .flat_map(|failure| failure.violations)
        .filter(|v| v.r#type == "MISSING")
        .map(|v| v.subject)
        .collect()
}

/// Fails unless the stream of a taken Execute: `what` says which.
///
/// # Errors
/// The frontend refused the Execute.
pub fn taken(executed: Executed, what: &str) -> Outcome<Streaming<Operation>> {
    match executed {
        Executed::Taken(stream) => Ok(*stream),
        Executed::Missing(named) => Err(Fail::new(format!(
            "{what}: Execute was refused MISSING for {named:?}"
        ))),
        Executed::Refused(status) => Err(Fail::new(format!(
            "{what}: Execute was refused {:?}: {}",
            status.code(),
            status.message()
        ))),
    }
}

/// `None` when the Execute was refused UNAVAILABLE (a store call within its error: it is asked
/// again), else what [`taken`] gives.
///
/// # Errors
/// The frontend refused the Execute otherwise.
pub fn taken_unless_unavailable(
    executed: Executed,
    what: &str,
) -> Outcome<Option<Streaming<Operation>>> {
    if executed.refused_code() == Some(Code::Unavailable) {
        return Ok(None);
    }
    taken(executed, what).map(Some)
}

/// The `ExecuteResponse` a done operation carries.
///
/// # Errors
/// The operation carries none, or one that does not decode.
pub fn response(op: &Operation) -> Outcome<ExecuteResponse> {
    let any = match &op.result {
        Some(operation::Result::Response(any)) => Some(any),
        _ => None,
    };
    let any = any.ctx(&format!("a done operation with no response: {op:?}"))?;
    ExecuteResponse::decode(any.value.as_slice()).ctx("the operation's ExecuteResponse")
}

#[cfg(test)]
#[path = "reapi_tests.rs"]
mod tests;
