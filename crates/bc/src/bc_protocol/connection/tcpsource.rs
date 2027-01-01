use crate::bc::model::*;
use crate::Result;
use crate::{bc::codex::BcCodex, Credentials};
use delegate::delegate;
use futures::{sink::Sink, stream::Stream};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::net::{TcpSocket, TcpStream};
use tokio_util::codec::{Decoder, Encoder, Framed};

/// Bound on how long `TcpStream::connect` may take to a single
/// destination before we give up. Real-world camera connects on the LAN
/// resolve in tens of milliseconds; the default OS connect timeout
/// (~75 s on Linux to a non-routable destination) makes a stale `dev`
/// or `relay` IP — including ones an attacker can steer us toward via
/// DNS hijack on `p2p*.reolink.com` — wedge a connection attempt for
/// over a minute. Discovery's outer `*TCP_WAIT` (4 s) caps that path,
/// but `BcCamera::new`'s direct-IP path otherwise relies entirely on
/// the caller's `tokio::time::timeout`. Belt-and-braces.
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

pub(crate) struct TcpSource {
	inner: Framed<TcpStream, BcCodex>,
}

impl TcpSource {
	pub(crate) async fn new<T: Into<String>, U: Into<String>>(
		addr: SocketAddr,
		username: T,
		password: Option<U>,
		debug: bool,
	) -> Result<TcpSource> {
		let stream = connect_to(addr).await?;

		let codex = if debug {
			BcCodex::new_with_debug(Credentials::new(username, password))
		} else {
			BcCodex::new(Credentials::new(username, password))
		};
		Ok(Self {
			inner: Framed::new(stream, codex),
		})
	}
}

impl Stream for TcpSource {
	type Item = std::result::Result<<BcCodex as Decoder>::Item, <BcCodex as Decoder>::Error>;

	delegate! {
		to Pin::new(&mut self.inner) {
			fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>>;
		}
	}

	delegate! {
		to self.inner {
			fn size_hint(&self) -> (usize, Option<usize>);
		}
	}
}

impl Sink<Bc> for TcpSource {
	type Error = <BcCodex as Encoder<Bc>>::Error;

	delegate! {
		to Pin::new(&mut self.inner) {
			fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>>;
			fn start_send(mut self: Pin<&mut Self>, item: Bc) -> std::result::Result<(), Self::Error>;
			fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>>;
			fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>>;
		}
	}
}

/// Have the system check that the device is still there (nvrlink patch). One that loses
/// power or its network doesn't close the connection, and nothing ever arrived to say so:
/// every request hung, and nothing reconnected.
fn notice_a_lost_device(stream: &TcpStream) -> std::io::Result<()> {
	let socket = socket2::SockRef::from(stream);
	// While nothing arrives: after 15 s of silence, every 5 s.
	let alive = socket2::TcpKeepalive::new()
		.with_time(Duration::from_secs(15))
		.with_interval(Duration::from_secs(5));
	#[cfg(unix)]
	let alive = alive.with_retries(3);
	socket.set_tcp_keepalive(&alive)?;
	// While something sent is unanswered, keepalive rests and Linux keeps resending for
	// about a quarter of an hour.
	#[cfg(target_os = "linux")]
	socket.set_tcp_user_timeout(Some(Duration::from_secs(30)))?;
	Ok(())
}

/// Helper to create a TcpStream with a connect timeout (see
/// [`TCP_CONNECT_TIMEOUT`]). Returns `Error::Io(TimedOut)` rather than
/// blocking on the OS connect syscall.
async fn connect_to(addr: SocketAddr) -> Result<TcpStream> {
	let socket = match addr {
		SocketAddr::V4(_) => TcpSocket::new_v4()?,
		SocketAddr::V6(_) => TcpSocket::new_v6()?,
	};

	match tokio::time::timeout(TCP_CONNECT_TIMEOUT, socket.connect(addr)).await {
		Ok(Ok(stream)) => {
			// Without it the connection still works; it only takes longer to notice a
			// device that is gone.
			if let Err(e) = notice_a_lost_device(&stream) {
				log::debug!("TCP keepalive for {addr}: {e}");
			}
			Ok(stream)
		}
		Ok(Err(e)) => Err(e.into()),
		Err(_) => Err(std::io::Error::new(
			std::io::ErrorKind::TimedOut,
			format!("TCP connect to {addr} timed out after {TCP_CONNECT_TIMEOUT:?}"),
		)
		.into()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_connection_checks_that_the_device_is_still_there() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let stream = connect_to(listener.local_addr().unwrap()).await.unwrap();
		let socket = socket2::SockRef::from(&stream);
		assert!(socket.keepalive().unwrap());
		#[cfg(target_os = "linux")]
		{
			assert_eq!(
				socket.tcp_keepalive_time().unwrap(),
				Duration::from_secs(15)
			);
			assert_eq!(
				socket.tcp_user_timeout().unwrap(),
				Some(Duration::from_secs(30))
			);
		}
	}
}
