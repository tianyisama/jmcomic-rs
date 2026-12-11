use axum::serve::Listener;
use std::{
    future::Future,
    io,
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, Sleep},
};

pub fn project_root() -> anyhow::Result<PathBuf> {
    if let Some(root) = std::env::var_os("JM_PROJECT_ROOT") {
        return Ok(PathBuf::from(root));
    }
    let executable = std::env::current_exe()?;
    if let Some(parent) = executable.parent() {
        if parent.join("option.yml").is_file() {
            return Ok(parent.to_path_buf());
        }
    }
    let cwd = std::env::current_dir()?;
    if let Some(root) = cwd
        .ancestors()
        .find(|root| root.join("option.yml").is_file())
    {
        return Ok(root.to_path_buf());
    }
    anyhow::bail!("未找到 option.yml，请将配置放在可执行文件旁或设置 JM_PROJECT_ROOT")
}

pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => tokio::select! {
                _=tokio::signal::ctrl_c()=>{},
                _=terminate.recv()=>{},
            },
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub struct LimitedListener {
    listener: TcpListener,
    capacity: Arc<Semaphore>,
    idle_timeout: Duration,
}
impl LimitedListener {
    pub fn new(listener: TcpListener, limit: usize, idle_timeout: Duration) -> Self {
        Self {
            listener,
            capacity: Arc::new(Semaphore::new(limit.max(1))),
            idle_timeout,
        }
    }
}
impl Listener for LimitedListener {
    type Io = Connection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let permit = self
                .capacity
                .clone()
                .acquire_owned()
                .await
                .expect("listener semaphore stays open");
            match self.listener.accept().await {
                Ok((socket, address)) => {
                    let _ = socket.set_nodelay(true);
                    return (
                        Connection {
                            socket,
                            _permit: permit,
                            idle: Box::pin(tokio::time::sleep(self.idle_timeout)),
                            idle_timeout: self.idle_timeout,
                        },
                        address,
                    );
                }
                Err(error) => {
                    drop(permit);
                    tracing::warn!(%error,"connection accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

pub struct Connection {
    socket: TcpStream,
    _permit: OwnedSemaphorePermit,
    idle: Pin<Box<Sleep>>,
    idle_timeout: Duration,
}
impl Connection {
    fn check_idle(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self.idle.as_mut().poll(cx).is_ready() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP connection idle timeout",
            ));
        }
        Ok(())
    }
    fn touch(&mut self) {
        self.idle.as_mut().reset(Instant::now() + self.idle_timeout);
    }
}
impl AsyncRead for Connection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check_idle(cx)?;
        let before = buf.filled().len();
        let result = Pin::new(&mut this.socket).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            this.touch();
        }
        result
    }
}
impl AsyncWrite for Connection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check_idle(cx)?;
        let result = Pin::new(&mut this.socket).poll_write(cx, buf);
        if matches!(result,Poll::Ready(Ok(n)) if n>0) {
            this.touch();
        }
        result
    }
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check_idle(cx)?;
        let result = Pin::new(&mut this.socket).poll_write_vectored(cx, bufs);
        if matches!(result,Poll::Ready(Ok(n)) if n>0) {
            this.touch();
        }
        result
    }
    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn connection_capacity_is_released_on_drop() {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let mut listener = LimitedListener::new(socket, 1, Duration::from_secs(10));
        let _first = TcpStream::connect(address).await.unwrap();
        let (accepted, _) = listener.accept().await;
        let _second = TcpStream::connect(address).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
        drop(accepted);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn inactive_connection_times_out() {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let mut listener = LimitedListener::new(socket, 1, Duration::from_millis(30));
        let _client = TcpStream::connect(address).await.unwrap();
        let (mut accepted, _) = listener.accept().await;
        let error = tokio::time::timeout(Duration::from_secs(1), accepted.read_u8())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
