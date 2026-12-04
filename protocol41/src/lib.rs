//! Wire format shared by the term41 daemon and its clients.

use std::io;

mod frame;

#[cfg(target_os = "linux")]
pub mod local;

pub use frame::MAX_FRAME_BYTES;
pub use frame::read_frame;
pub use frame::read_frame_with_limit;
pub use frame::write_frame;
pub use frame::write_frame_with_limit;
#[cfg(any(unix, windows))]
pub use interprocess::local_socket::Stream as LocalStream;
#[cfg(any(unix, windows))]
pub use interprocess::local_socket::traits::Stream as LocalStreamExt;

include!(concat!(env!("OUT_DIR"), "/term41.rs"));

/// Payload limits for the handshake and one-shot session management.
pub const MAX_HELLO_BYTES: usize = 4 * 1024;
pub const MAX_CONTROL_BYTES: usize = 128 * 1024;

/// Reply to the first request on a connection. A zero request ID cannot be
/// correlated, so the caller should close the connection without a reply.
/// A protocol error reply also ends the handshake.
pub fn accept_hello(
    request: Envelope,
    daemon_instance_id: [u8; 16],
    supported_capabilities: &[Capability],
) -> io::Result<Envelope> {
    use envelope::Body;

    if request.request_id == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Hello requires a nonzero request ID",
        ));
    }
    let body = match request.body {
        Some(Body::Hello(hello)) => Body::Welcome(Welcome {
            daemon_instance_id: daemon_instance_id.to_vec(),
            capabilities: supported_capabilities
                .iter()
                .map(|capability| *capability as i32)
                .filter(|capability| hello.capabilities.contains(capability))
                .collect(),
        }),
        _ => Body::Error(ProtocolError {
            code: ErrorCode::InvalidRequest.into(),
            message: "Expected Hello as the first request".into(),
        }),
    };
    Ok(Envelope {
        request_id: request.request_id,
        body: Some(body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::Body;

    fn hello() -> Envelope {
        Envelope {
            request_id: 42,
            body: Some(Body::Hello(Hello {
                capabilities: vec![i32::MAX],
            })),
        }
    }

    #[test]
    fn welcomes_a_client_with_unknown_capabilities() {
        let daemon_instance_id = [7; 16];
        let request = hello();
        let mut wire = Vec::new();
        write_frame(&mut wire, &request).unwrap();
        let decoded = read_frame(&mut wire.as_slice()).unwrap().unwrap();
        assert_eq!(decoded, request);
        let reply =
            accept_hello(decoded, daemon_instance_id, &[Capability::SessionControl]).unwrap();
        assert_eq!(reply.request_id, 42);
        let Some(Body::Welcome(welcome)) = reply.body else {
            panic!("Expected Welcome");
        };
        assert_eq!(welcome.daemon_instance_id, daemon_instance_id);
        assert!(welcome.capabilities.is_empty());
    }

    #[test]
    fn rejects_a_request_without_a_hello() {
        let reply = accept_hello(
            Envelope {
                request_id: 42,
                body: None,
            },
            [7; 16],
            &[],
        )
        .unwrap();
        assert_eq!(reply.request_id, 42);
        let Some(Body::Error(error)) = reply.body else {
            panic!("Expected a protocol error");
        };
        assert_eq!(error.code(), ErrorCode::InvalidRequest);
    }

    #[test]
    fn refuses_an_uncorrelatable_hello() {
        let mut request = hello();
        request.request_id = 0;
        assert_eq!(
            accept_hello(request, [7; 16], &[]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
