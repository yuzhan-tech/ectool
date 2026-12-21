use ectool::{
    serial::at,
    transport::{CancellationToken, Transport},
};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

enum Step {
    Data(Vec<u8>),
    Error(io::ErrorKind),
    Cancel,
}
struct Stream {
    steps: VecDeque<Step>,
    written: Arc<Mutex<Vec<u8>>>,
    cancel: CancellationToken,
    read_only: bool,
}
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.steps.pop_front() {
            Some(Step::Data(data)) => {
                let n = buf.len().min(data.len());
                buf[..n].copy_from_slice(&data[..n]);
                if n < data.len() {
                    self.steps.push_front(Step::Data(data[n..].to_vec()));
                }
                Ok(n)
            }
            Some(Step::Error(kind)) => Err(kind.into()),
            Some(Step::Cancel) => {
                self.cancel.cancel();
                Err(io::ErrorKind::TimedOut.into())
            }
            None => Ok(0),
        }
    }
}
impl Write for Stream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.read_only {
            return Err(io::ErrorKind::Unsupported.into());
        }
        // Exercise write_all rather than assuming writes are complete.
        let n = data.len().min(2);
        self.written.lock().unwrap().extend_from_slice(&data[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Transport for Stream {
    fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        assert!(!timeout.is_zero());
        assert!(timeout <= Duration::from_millis(800));
        Ok(())
    }
}
fn stream(steps: Vec<Step>, cancel: &CancellationToken) -> Stream {
    Stream {
        steps: steps.into(),
        written: Arc::default(),
        cancel: cancel.clone(),
        read_only: false,
    }
}
#[test]
fn download_entry_uses_caller_transport_and_handles_partial_writes() {
    let cancel = CancellationToken::new();
    let mut s = stream(vec![], &cancel);
    at::enter_download_mode_with_transport(&mut s).unwrap();
    assert_eq!(&*s.written.lock().unwrap(), at::ENTER_DOWNLOAD_COMMAND);
}
#[test]
fn at_handles_fragmented_terminal_response_and_retains_consumed_suffix() {
    let cancel = CancellationToken::new();
    let mut s = stream(
        vec![
            Step::Error(io::ErrorKind::TimedOut),
            Step::Data(b"echo OKAY\r\nO".to_vec()),
            Step::Data(b"K\r\n+URC\r\n".to_vec()),
        ],
        &cancel,
    );
    let response = at::transact(&mut s, "AT", Duration::from_secs(1), &cancel).unwrap();
    assert_eq!(response, b"echo OKAY\r\nOK\r\n+URC\r\n");
    assert_eq!(&*s.written.lock().unwrap(), b"AT\r\n");
}
#[test]
fn at_remote_errors_are_terminal_responses() {
    for terminal in ["ERROR", "+CME ERROR: 10", "+CMS ERROR: 42"] {
        let cancel = CancellationToken::new();
        let bytes = format!("\r\n{terminal}\r\n").into_bytes();
        let mut s = stream(vec![Step::Data(bytes.clone())], &cancel);
        assert_eq!(
            at::transact(&mut s, "AT", Duration::from_secs(1), &cancel).unwrap(),
            bytes
        );
    }
}
#[test]
fn at_rejects_injected_lines_eof_oversized_response_and_transport_errors() {
    let cancel = CancellationToken::new();
    for command in ["", "AT\nOFF", "AT\0", "AT\r"] {
        let mut s = stream(vec![], &cancel);
        assert!(at::transact(&mut s, command, Duration::from_secs(1), &cancel).is_err());
        assert!(s.written.lock().unwrap().is_empty());
    }
    for steps in [
        vec![],
        vec![Step::Data(vec![b'x'; 65537])],
        vec![Step::Error(io::ErrorKind::BrokenPipe)],
    ] {
        assert!(at::transact(
            &mut stream(steps, &cancel),
            "AT",
            Duration::from_secs(1),
            &cancel
        )
        .is_err());
    }
}
#[test]
fn at_cancellation_stops_inflight_and_prevents_new_writes() {
    let cancel = CancellationToken::new();
    let mut s = stream(vec![Step::Cancel], &cancel);
    assert!(format!(
        "{:#}",
        at::transact(&mut s, "AT", Duration::from_secs(1), &cancel).unwrap_err()
    )
    .contains("cancelled"));
    let mut untouched = stream(vec![], &cancel);
    assert!(at::transact(&mut untouched, "AT", Duration::from_secs(1), &cancel).is_err());
    assert!(untouched.written.lock().unwrap().is_empty());
}
#[test]
fn at_times_out_on_a_live_transport_without_terminal_reply() {
    struct Idle;
    impl Read for Idle {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }
    impl Write for Idle {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Transport for Idle {
        fn set_timeout(&mut self, _: Duration) -> io::Result<()> {
            Ok(())
        }
    }
    assert!(at::transact(
        &mut Idle,
        "AT",
        Duration::from_millis(5),
        &CancellationToken::new()
    )
    .unwrap_err()
    .to_string()
    .contains("timed out"));
}

#[cfg(feature = "unilog")]
mod capture {
    use super::*;
    use ectool::unilog::{run_with_connector, CaptureOptions, ComdbVersionCheck};
    use ectool::Connector;
    struct Connections {
        streams: VecDeque<Stream>,
        opens: usize,
    }
    impl Connector for Connections {
        fn connect(&mut self, _: &CancellationToken) -> anyhow::Result<Box<dyn Transport>> {
            self.opens += 1;
            Ok(Box::new(
                self.streams
                    .pop_front()
                    .ok_or_else(|| anyhow::anyhow!("device unavailable"))?,
            ))
        }
    }
    fn options() -> CaptureOptions {
        CaptureOptions {
            comdb: None,
            raw: true,
            phy: true,
            owner: vec![],
            module: vec![],
            sub: vec![],
            level: vec![],
            out: None,
            append: false,
            comdb_version_check: ComdbVersionCheck::Off,
        }
    }
    #[test]
    fn capture_reconnects_on_eof_and_disconnect_and_preserves_all_raw_bytes() {
        let cancel = CancellationToken::new();
        let mut c = Connections {
            streams: vec![
                stream(vec![Step::Data(vec![1, 2])], &cancel),
                stream(
                    vec![Step::Data(vec![3]), Step::Error(io::ErrorKind::BrokenPipe)],
                    &cancel,
                ),
                stream(vec![Step::Data(vec![4, 5]), Step::Cancel], &cancel),
            ]
            .into(),
            opens: 0,
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("capture.bin");
        let mut o = options();
        o.out = Some(path.clone());
        run_with_connector(o, &mut c, &cancel).unwrap();
        assert_eq!(c.opens, 3);
        assert_eq!(std::fs::read(path).unwrap(), [1, 2, 3, 4, 5]);
    }
    #[test]
    fn timeout_does_not_reconnect_but_connector_failure_propagates() {
        let cancel = CancellationToken::new();
        let mut c = Connections {
            streams: vec![stream(
                vec![
                    Step::Error(io::ErrorKind::TimedOut),
                    Step::Error(io::ErrorKind::WouldBlock),
                    Step::Cancel,
                ],
                &cancel,
            )]
            .into(),
            opens: 0,
        };
        run_with_connector(options(), &mut c, &cancel).unwrap();
        assert_eq!(c.opens, 1);
        let cancel = CancellationToken::new();
        let mut c = Connections {
            streams: vec![stream(vec![], &cancel)].into(),
            opens: 0,
        };
        assert!(format!(
            "{:#}",
            run_with_connector(options(), &mut c, &cancel).unwrap_err()
        )
        .contains("device unavailable"));
    }
    #[test]
    fn pre_cancel_and_output_conflict_never_open_device() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut c = Connections {
            streams: VecDeque::new(),
            opens: 0,
        };
        run_with_connector(options(), &mut c, &cancel).unwrap();
        assert_eq!(c.opens, 0);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("existing");
        std::fs::write(&path, b"keep").unwrap();
        let mut o = options();
        o.out = Some(path.clone());
        assert!(run_with_connector(o, &mut c, &CancellationToken::new()).is_err());
        assert_eq!(c.opens, 0);
        assert_eq!(std::fs::read(path).unwrap(), b"keep");
    }
    #[test]
    fn version_probe_uses_generic_transport_and_cancellation() {
        let cancel = CancellationToken::new();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("db.txt");
        std::fs::write(&db,"DbVersion\n156712303,100\n<end>\n0,0,0,0,PHY_ONLINE,MOD,Site,P_INFO,swLogPrintf(\"value=%d \");\n").unwrap();
        let s = stream(vec![Step::Cancel], &cancel);
        let writes = s.written.clone();
        let mut c = Connections {
            streams: vec![s].into(),
            opens: 0,
        };
        let mut o = options();
        o.raw = false;
        o.comdb = Some(db);
        o.comdb_version_check = ComdbVersionCheck::Strict;
        run_with_connector(o, &mut c, &cancel).unwrap();
        assert_eq!(&*writes.lock().unwrap(), b"^logversion\r\n");
    }
    #[test]
    fn read_only_probe_warns_by_default_but_strict_errors() {
        for strict in [false, true] {
            let cancel = CancellationToken::new();
            let tmp = tempfile::tempdir().unwrap();
            let db = tmp.path().join("db.txt");
            std::fs::write(&db, "DbVersion\n156712303,100\n<end>\n").unwrap();
            let mut s = stream(vec![Step::Cancel], &cancel);
            s.read_only = true;
            let mut c = Connections {
                streams: vec![s].into(),
                opens: 0,
            };
            let mut o = options();
            o.raw = false;
            o.comdb = Some(db);
            o.comdb_version_check = if strict {
                ComdbVersionCheck::Strict
            } else {
                ComdbVersionCheck::Default
            };
            let result = run_with_connector(o, &mut c, &cancel);
            if strict {
                assert!(format!("{:#}", result.unwrap_err()).contains("logversion command"));
            } else {
                result.unwrap();
            }
        }
    }
}
