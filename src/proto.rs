use rustix::net::{
    self, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
};

const MAX_FRAME: usize = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Payload {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_env: Vec<(Vec<u8>, Vec<u8>)>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Submission {
    pub payload: Payload,
    pub cwd: String,
    pub memory_gib: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steady_time_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub quiet: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusive: Vec<String>,
    pub pin_cpu: Option<u32>,
    pub label: String,
    pub blocking: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Request {
    Submit { job: Submission },
    Attach { id: i64 },
    Cancel { id: i64 },
    Wait { id: i64 },
    Poke,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Response {
    Submitted { id: i64 },
    Queued,
    Waiting { reason: String },
    Running,
    Disturbed,
    Message { message: String },
    Exit { code: i32 },
    Ok,
    Error { message: String },
}

pub fn check_peer(socket: &UnixStream) -> io::Result<()> {
    let peer = net::sockopt::socket_peercred(socket)?;
    if peer.uid != rustix::process::getuid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "peer uid does not match",
        ));
    }
    Ok(())
}

pub fn send<T: Serialize>(
    mut socket: &UnixStream,
    message: &T,
    fds: &[BorrowedFd<'_>],
) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    if body.len() > MAX_FRAME || fds.len() > 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame exceeds protocol limits",
        ));
    }
    let header = (body.len() as u32).to_be_bytes();
    if fds.is_empty() {
        socket.write_all(&header)?;
    } else {
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        ancillary.push(SendAncillaryMessage::ScmRights(fds));
        let sent = net::sendmsg(
            socket.as_fd(),
            &[io::IoSlice::new(&header)],
            &mut ancillary,
            SendFlags::NOSIGNAL,
        )?;
        socket.write_all(&header[sent..])?;
    }
    socket.write_all(&body)
}

pub fn receive<T: DeserializeOwned>(mut socket: &UnixStream) -> io::Result<(T, Vec<OwnedFd>)> {
    let mut header = [0; 4];
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let result = net::recvmsg(
        socket,
        &mut [io::IoSliceMut::new(&mut header)],
        &mut ancillary,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    let mut fds = Vec::new();
    for message in ancillary.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = message {
            fds.extend(rights);
        }
    }
    if result.flags.contains(net::ReturnFlags::CTRUNC) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated ancillary data",
        ));
    }
    if result.bytes == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    socket.read_exact(&mut header[result.bytes..])?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0; len];
    socket.read_exact(&mut body)?;
    Ok((serde_json::from_slice(&body)?, fds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfers_descriptors_with_frame() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let (read, write) = rustix::pipe::pipe().unwrap();
        send(&sender, &Request::Attach { id: 42 }, &[write.as_fd()]).unwrap();
        let (request, fds): (Request, _) = receive(&receiver).unwrap();
        assert!(matches!(request, Request::Attach { id: 42 }));
        assert_eq!(fds.len(), 1);
        assert!(
            rustix::io::fcntl_getfd(&fds[0])
                .unwrap()
                .contains(rustix::io::FdFlags::CLOEXEC)
        );
        rustix::io::write(&fds[0], b"test").unwrap();
        let mut buffer = [0; 4];
        assert_eq!(rustix::io::read(&read, &mut buffer[..]).unwrap(), 4);
        assert_eq!(&buffer, b"test");
    }
}
