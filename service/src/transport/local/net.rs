use std::{
    io,
    path::Path,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::{
    fs,
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream, tcp},
};

use super::endpoint::LocalAddr;

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream, unix};

#[cfg(not(unix))]
mod unix {
    use super::*;

    macro_rules! impl_async_read {
        ($ty:ty) => {
            impl AsyncRead for $ty {
                fn poll_read(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                    _: &mut ReadBuf<'_>,
                ) -> Poll<Result<(), io::Error>> {
                    Poll::Ready(unsupported())
                }
            }
        };
    }

    macro_rules! impl_async_write {
        ($ty:ty) => {
            impl AsyncWrite for $ty {
                fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                    Poll::Ready(unsupported())
                }

                fn poll_shutdown(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                ) -> Poll<io::Result<()>> {
                    Poll::Ready(unsupported())
                }

                fn poll_write(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                    _: &[u8],
                ) -> Poll<Result<usize, io::Error>> {
                    Poll::Ready(unsupported())
                }
            }
        };
    }

    pub struct SocketAddr;

    impl SocketAddr {
        pub fn as_pathname(&self) -> Option<&Path> {
            None
        }
    }

    pub struct OwnedReadHalf;

    impl_async_read!(OwnedReadHalf);

    pub struct OwnedWriteHalf;

    impl_async_write!(OwnedWriteHalf);

    pub struct UnixListener;

    impl UnixListener {
        pub fn bind(_: impl AsRef<Path>) -> Result<Self, io::Error> {
            unsupported()
        }

        pub async fn accept(&self) -> Result<(UnixStream, SocketAddr), io::Error> {
            unsupported()
        }

        pub fn local_addr(&self) -> Result<unix::SocketAddr, io::Error> {
            unsupported()
        }
    }

    pub struct UnixStream;

    impl UnixStream {
        pub async fn connect(_: impl AsRef<Path>) -> Result<Self, io::Error> {
            unsupported()
        }

        pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
            (OwnedReadHalf, OwnedWriteHalf)
        }
    }

    impl_async_read!(UnixStream);
    impl_async_write!(UnixStream);

    fn unsupported<T>() -> Result<T, io::Error> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unix domain sockets are not supported on this platform",
        ))
    }
}

#[cfg(not(unix))]
pub(super) use unix::{UnixListener, UnixStream};

pub(super) enum LocalListener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl LocalListener {
    pub async fn bind(addr: LocalAddr) -> Result<Self, io::Error> {
        match addr {
            LocalAddr::Tcp(addr) => Ok(Self::Tcp(TcpListener::bind(addr).await?)),
            LocalAddr::Unix(path) => {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir).await?;
                }

                remove_stale_socket(&path).await?;

                Ok(Self::Unix(UnixListener::bind(path)?))
            }
        }
    }

    pub async fn accept(&self) -> Result<LocalStream, io::Error> {
        match self {
            Self::Tcp(inner) => {
                let (stream, _addr) = inner.accept().await?;
                Ok(LocalStream::Tcp(stream))
            }
            Self::Unix(inner) => {
                let (stream, _addr) = inner.accept().await?;
                Ok(LocalStream::Unix(stream))
            }
        }
    }

    pub fn local_addr(&self) -> Result<LocalAddr, io::Error> {
        match self {
            Self::Tcp(inner) => Ok(LocalAddr::Tcp(inner.local_addr()?)),
            Self::Unix(inner) => {
                let addr = inner.local_addr()?;
                let path = addr.as_pathname().map(Path::to_owned).unwrap_or_default();

                Ok(LocalAddr::Unix(path))
            }
        }
    }
}

/// Removes the unix socket file at `path` if it's been left behind by a listener which no longer
/// exists (e.g. the service crashed, or the listener's socket got invalidated and is being rebound).
/// Otherwise binding to it would fail with `AddrInUse`. The file is left alone if it's not a socket
/// or if something is still listening on it, in which case the subsequent bind fails as before.
#[cfg(unix)]
async fn remove_stale_socket(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;

    match fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_socket() => (),
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }

    match UnixStream::connect(path).await {
        // Nobody is listening on the socket so it's stale.
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            tracing::debug!(?path, "removing stale unix socket");

            match fs::remove_file(path).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        }
        // Either something is listening on it or we can't tell. Leave it to the bind.
        Ok(_) | Err(_) => Ok(()),
    }
}

#[cfg(not(unix))]
async fn remove_stale_socket(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) enum LocalIo<Tcp, Unix> {
    Tcp(Tcp),
    Unix(Unix),
}

pub(super) type LocalStream = LocalIo<TcpStream, UnixStream>;
pub(super) type LocalOwnedReadHalf = LocalIo<tcp::OwnedReadHalf, unix::OwnedReadHalf>;
pub(super) type LocalOwnedWriteHalf = LocalIo<tcp::OwnedWriteHalf, unix::OwnedWriteHalf>;

impl LocalStream {
    pub async fn connect(addr: &LocalAddr) -> Result<Self, io::Error> {
        match addr {
            LocalAddr::Tcp(addr) => Ok(Self::Tcp(TcpStream::connect(addr).await?)),
            LocalAddr::Unix(path) => Ok(Self::Unix(UnixStream::connect(path).await?)),
        }
    }

    pub fn into_split(self) -> (LocalOwnedReadHalf, LocalOwnedWriteHalf) {
        match self {
            Self::Tcp(inner) => {
                let (reader, writer) = inner.into_split();
                (
                    LocalOwnedReadHalf::Tcp(reader),
                    LocalOwnedWriteHalf::Tcp(writer),
                )
            }
            Self::Unix(inner) => {
                let (reader, writer) = inner.into_split();
                (
                    LocalOwnedReadHalf::Unix(reader),
                    LocalOwnedWriteHalf::Unix(writer),
                )
            }
        }
    }
}

impl<Tcp, Unix> AsyncRead for LocalIo<Tcp, Unix>
where
    Tcp: AsyncRead + Unpin,
    Unix: AsyncRead + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(inner) => Pin::new(inner).poll_read(cx, buf),
            Self::Unix(inner) => Pin::new(inner).poll_read(cx, buf),
        }
    }
}

impl<Tcp, Unix> AsyncWrite for LocalIo<Tcp, Unix>
where
    Tcp: AsyncWrite + Unpin,
    Unix: AsyncWrite + Unpin,
{
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(inner) => Pin::new(inner).poll_flush(cx),
            Self::Unix(inner) => Pin::new(inner).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(inner) => Pin::new(inner).poll_shutdown(cx),
            Self::Unix(inner) => Pin::new(inner).poll_shutdown(cx),
        }
    }

    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(inner) => Pin::new(inner).poll_write(cx, buf),
            Self::Unix(inner) => Pin::new(inner).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(inner) => Pin::new(inner).poll_write_vectored(cx, bufs),
            Self::Unix(inner) => Pin::new(inner).poll_write_vectored(cx, bufs),
        }
    }
}
