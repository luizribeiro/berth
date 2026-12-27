//! Consoles, commands and ports of a guest. Whoever has one open is asked again and again whether
//! it still may.

use std::{pin::pin, time::Duration};

use berth_api::{ConnectQuery, ConsoleQuery, ExecQuery, Problem, StreamChannel, VmPath, ops};
use berth_auth::Target;
use berth_service::{StreamFrame, StreamRequest, VmStream};
use berth_transport::{ApiStream, BoxIo, StreamError, StreamReceiver, StreamSender};
use berth_types::{ExecRequest, Name, VmRef};

use super::{
    call::{Also, Call},
    remote::RECHECK,
    reply::Reply,
    routes::{Routes, invalid},
};

/// Recorded output that a console shows first when nobody says how much.
const REPLAY: u32 = 64 << 10;

/// How long a client that reads nothing keeps its connection after the stream has ended.
const GOODBYE: Duration = Duration::from_secs(5);

/// Bytes of a command that the audit log keeps.
const NOTED: usize = 512;

pub fn add(routes: &mut Routes) {
    routes.add_raw(&ops::VM_CONSOLE, |call, _: VmPath, query| {
        let ConsoleQuery { replay_bytes, .. } = query;
        let replay_bytes = replay_bytes.unwrap_or(REPLAY);
        open(call, StreamRequest::Console { replay_bytes })
    });
    routes.add_raw(&ops::VM_EXEC, exec);
    routes.add_raw(&ops::VM_CONNECT, |call, _: VmPath, query| {
        let ConnectQuery { port, .. } = query;
        open(call, StreamRequest::Connect { port })
    });
}

async fn exec(call: Call, _: VmPath, query: ExecQuery) -> Result<Reply, Problem> {
    call.screen(call.found()?).await?;
    let request: ExecRequest = serde_json::from_str(&query.request).map_err(invalid)?;
    if request.argv.is_empty() {
        return Err(invalid("a command needs at least a program"));
    }
    open(call, StreamRequest::Exec(request)).await
}

/// What the audit log says about a stream besides the VM.
fn note(request: &StreamRequest) -> Option<String> {
    match request {
        StreamRequest::Console { .. } => None,
        StreamRequest::Connect { port } => Some(format!("port {port}")),
        StreamRequest::Exec(exec) => {
            let mut argv = format!("{:?}", exec.argv);
            if argv.len() > NOTED {
                argv.truncate(argv.floor_char_boundary(NOTED));
                argv.push_str("...");
            }
            Some(argv)
        }
    }
}

async fn open(call: Call, request: StreamRequest) -> Result<Reply, Problem> {
    let target = call.found()?;
    let permit = match note(&request) {
        Some(note) => call.permit_noting(target, &note).await?,
        None => call.permit(target, Also::NOTHING).await?,
    };
    let (reply, io) = call.accept_stream()?;
    // Whoever connects to a port may end one direction and go on in the other, as in TCP.
    let takes_control = !matches!(request, StreamRequest::Console { .. });
    let stream = (call.deps().late.vms()?.stream(&permit, request.clone())).await?;
    if let (Some(forward), Some(note)) = (stream.forward, note(&request)) {
        let note = format!("{note}, through the port forward {forward}");
        call.permit_noting(target, &note).await?;
    }
    tokio::spawn(async move {
        if let Ok(io) = io.await {
            run(&call, io, stream, takes_control).await;
        }
    });
    Ok(reply)
}

/// Copies both ways until one side is finished or the caller may no longer look.
async fn run(call: &Call, io: BoxIo, stream: VmStream, takes_control: bool) {
    let (mut sender, mut receiver) = ApiStream::server(io).await.split();
    let VmStream {
        input, mut output, ..
    } = stream;
    let ended = {
        let mut from_guest = pin!(send(&mut sender, &mut output));
        let mut from_client = pin!(receive(&mut receiver, &input, takes_control));
        let mut forbidden = pin!(call.permission_ends());
        tokio::select! {
            sent = &mut from_guest => sent.map(|()| None),
            received = &mut from_client => received.map(Some),
            why = &mut forbidden => Ok(Some(why)),
        }
    };
    // The guest's side ends now, whatever the client does.
    drop((input, output));
    let goodbye = async {
        match ended {
            Ok(None) => sender.close().await,
            Ok(Some(why)) => sender.abort(&why).await,
            Err(error) => sender.abort(&error.to_string()).await,
        }
    };
    match tokio::time::timeout(GOODBYE, goodbye).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::debug!(%error, op = call.spec.id, "a stream did not end cleanly");
        }
        Err(_) => tracing::debug!(
            op = call.spec.id,
            "a client did not read the end of a stream"
        ),
    }
}

async fn send(
    sender: &mut StreamSender,
    output: &mut tokio::sync::mpsc::Receiver<StreamFrame>,
) -> Result<(), StreamError> {
    while let Some(StreamFrame { channel, data }) = output.recv().await {
        sender.send(channel, data).await?;
    }
    Ok(())
}

/// Returns why the stream ends.
async fn receive(
    receiver: &mut StreamReceiver,
    input: &tokio::sync::mpsc::Sender<StreamFrame>,
    takes_control: bool,
) -> Result<String, StreamError> {
    while let Some((channel, data)) = receiver.recv().await? {
        let fits =
            channel == StreamChannel::Stdin || (takes_control && channel == StreamChannel::Control);
        if !fits {
            return Ok("a client cannot send on this channel".to_owned());
        }
        // The guest is gone, and what it said last may still be on its way out.
        if input.send(StreamFrame { channel, data }).await.is_err() {
            return std::future::pending().await;
        }
    }
    Ok("the client is finished".to_owned())
}

impl Call {
    /// Resolves with the reason once the caller may no longer do what it was allowed to do.
    async fn permission_ends(&self) -> String {
        let withdrawn = || "the permission was withdrawn".to_owned();
        let Ok(mut changes) = self.deps().late.fleet().map(|fleet| fleet.roster_changes()) else {
            return withdrawn();
        };
        loop {
            tokio::select! {
                Ok(()) = changes.changed() => {}
                () = tokio::time::sleep(RECHECK) => {}
            }
            if !self.is_live().await {
                return withdrawn();
            }
            match self.found_again().await {
                Ok(target) if self.may(&target) => {}
                Ok(_) => return withdrawn(),
                Err(problem) => return problem.detail,
            }
        }
    }

    /// The same VM as it is now.
    async fn found_again(&self) -> Result<Target, Problem> {
        let id = self.found()?.vm;
        let id = id.ok_or_else(|| invalid("the path names no VM"))?;
        let vms = self.deps().late.vms()?;
        vms.target(&VmRef::Id(id), &Name::default_project()).await
    }
}
