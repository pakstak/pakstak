use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct MockRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) headers: HashMap<String, String>,
}

pub(super) struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockResponse {
    pub(super) fn ok(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body,
        }
    }

    pub(super) fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    fn write_to(self, writer: &mut impl Write) -> io::Result<()> {
        write!(
            writer,
            "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.status,
            reason_phrase(self.status),
            self.body.len()
        )?;
        for (name, value) in self.headers {
            write!(writer, "{}: {}\r\n", name, value)?;
        }
        writer.write_all(b"\r\n")?;
        writer.write_all(&self.body)
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Unknown",
    }
}

fn serve_connection(
    mut stream: impl io::Read + Write,
    response: MockResponse,
) -> io::Result<MockRequest> {
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or_default().to_owned();
    let path = request_parts.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();

    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    response.write_to(reader.get_mut())?;
    reader.get_mut().flush()?;
    Ok(MockRequest {
        method,
        path,
        headers,
    })
}

pub(super) struct MockServer {
    certificate_der: Vec<u8>,
    authority: String,
    responses: Arc<Mutex<VecDeque<MockResponse>>>,
    requests: Arc<Mutex<VecDeque<MockRequest>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockServer {
    pub(super) fn new() -> Self {
        let certificate = generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
        let certificate_der = certificate.cert.der().to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();

        let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            certificate.signing_key.serialize_der(),
        ));
        let tls_config = ServerConfig::builder_with_provider(Arc::new(super::rustls_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(certificate_der.clone())],
                private_key,
            )
            .unwrap();
        let tls_config = Arc::new(tls_config);

        let responses = Arc::new(Mutex::new(VecDeque::<MockResponse>::new()));
        let requests = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let queued_responses = Arc::clone(&responses);
        let recorded_requests = Arc::clone(&requests);
        let serving_stop = Arc::clone(&stop);
        let connections = std::iter::from_fn(move || {
            loop {
                if serving_stop.load(Ordering::Relaxed) {
                    return None;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        let connection = ServerConnection::new(Arc::clone(&tls_config)).unwrap();
                        return Some(StreamOwned::new(connection, stream));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(error) => panic!("failed to accept mock server connection: {}", error),
                }
            }
        });
        let thread = thread::spawn(move || {
            for mut connection in connections {
                let response = queued_responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("no response configured for request");
                let request = serve_connection(&mut connection, response)
                    .expect("failed to serve mock HTTP request");
                recorded_requests.lock().unwrap().push_back(request);
            }
        });

        Self {
            certificate_der,
            authority,
            responses,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    pub(super) fn respond(&self, response: MockResponse) {
        self.responses.lock().unwrap().push_back(response);
    }

    pub(super) fn authority(&self) -> &str {
        &self.authority
    }

    pub(super) fn certificate_der(&self) -> &[u8] {
        &self.certificate_der
    }

    pub(super) fn read_request(&mut self) -> Option<MockRequest> {
        self.requests.lock().unwrap().pop_front()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
