#[macro_export]
macro_rules! timed_debug {
    ($msg:expr, $expr:expr) => {{
        #[cfg(debug_assertions)]
        {
            use std::time::Instant;
            let start = Instant::now();
            let result = $expr;
            log::debug!("{}: {:?}", $msg, start.elapsed());
            result
        }

        #[cfg(not(debug_assertions))]
        {
            $expr
        }
    }};
}

pub mod sync;
use crate::frame::command::{Command, CommandResult};
use crate::frame::{Frame, FrameError};
use crate::frequency_references::Spectrum;
use log::{debug, info, warn};
use std::fmt;
use std::io::{self};
use std::time::Duration;

#[cfg(feature = "async")]
mod async_impl;

#[cfg(feature = "async")]
pub use async_impl::*;

const TIMEOUT_WAITING_PACKET: u64 = 150;

pub struct Connector<S> {
    #[cfg(feature = "async")]
    pub(crate) inventory_rx: bytes::BytesMut,
    #[cfg(feature = "async")]
    pub(crate) pending_inventory: Option<u8>,
    socket: S,
    total_number_of_antennas: u8,
    /// Potenza di lavoro da 0 a 33 db
    /// con un solo valore andremo ad impostare su tutte le antenne la medesima potenza
    /// con più valori ogni antenna avrà la sua potenza distinta
    output_power: Vec<u8>,
    working_freq_setup: (Spectrum, f64, f64),
    pub(crate) timeout_waiting_packet: Duration,
}

impl<S> Connector<S> {
    pub fn new(
        socket: S,
        total_number_of_antennas: u8,
        output_power: Vec<u8>,
        working_freq_setup: (Spectrum, f64, f64),
        timeout_waiting_packet: Option<Duration>,
    ) -> Self {
        Connector {
            #[cfg(feature = "async")]
            inventory_rx: bytes::BytesMut::new(),
            #[cfg(feature = "async")]
            pending_inventory: None,
            socket,
            total_number_of_antennas: total_number_of_antennas,
            working_freq_setup,
            output_power,
            timeout_waiting_packet: timeout_waiting_packet
                .unwrap_or(Duration::from_millis(TIMEOUT_WAITING_PACKET)),
        }
    }
    pub fn into_inner(self) -> S {
        self.socket
    }

    fn reference_frequency(&self) -> f64 {
        ((self.working_freq_setup.1 + self.working_freq_setup.2) / 2.0).trunc()
    }
}

fn core_build_fast_switching_antennas(antennas: Vec<(u8, f64)>, default_stay: u8) -> Vec<(u8, u8)> {
    let mut out = vec![];
    for (id_antenna, vswr) in antennas.iter() {
        // threshold per eliminare le antenne con vswr troppo alto
        if *vswr < 2.0 {
            out.push((*id_antenna, default_stay));
        }
    }
    out
}

fn core_map_get_rf_port_return_loss(
    antennas: &mut Vec<(u8, f64)>,
    antenna_id: u8,
    rs: CommandResult,
) {
    if let CommandResult::GetRfPortReturnLoss(vswr_res) = rs {
        match vswr_res {
            Ok(vswr) => {
                antennas.push((antenna_id, vswr));
                info!("Antenna {}: VSWR = {:.2}", antenna_id, vswr);
            }
            Err(e) => {
                warn!("Antenna {}: Error getting Return Loss: {}", antenna_id, e);
            }
        }
    }
}

fn command_to_frame_bytes(cmd: &Command) -> Result<Vec<u8>, FrameError> {
    let frame = Frame::new(cmd)?;
    let bytes = frame.to_bytes();
    debug_print_vec("TX", &bytes);
    Ok(bytes)
}

fn debug_print_vec(placeholder: &str, response: &[u8]) {
    debug!(
        "[{placeholder}] [{}]",
        response
            .iter()
            .map(|b| format!("0x{:02X}", b))
            .collect::<Vec<_>>()
            .join(",")
    );
}

#[derive(Debug)]
pub enum ConnectorError {
    Io(io::Error),
    Timeout,
    FailedSetting(String),
    SerialRead(String),
    Frame(FrameError),
    TagReadError(String),
}

impl fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectorError::Io(e) => write!(f, "IO error: {}", e),
            ConnectorError::Timeout => write!(f, "Timeout"),
            ConnectorError::SerialRead(msg) => write!(f, "Serial read error: {}", msg),
            ConnectorError::FailedSetting(msg) => write!(f, "Failed Setting: {}", msg),
            ConnectorError::Frame(err) => write!(f, "Frame error: {}", err),
            ConnectorError::TagReadError(msg) => write!(f, "Tag Read Error: {}", msg),
        }
    }
}

impl From<io::Error> for ConnectorError {
    fn from(err: io::Error) -> Self {
        ConnectorError::Io(err)
    }
}

impl From<FrameError> for ConnectorError {
    fn from(err: FrameError) -> Self {
        ConnectorError::Frame(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector::sync::SyncIO;
    use std::io::{self, Read, Write};

    struct MockPort {
        read_data: Vec<Result<Vec<u8>, io::Error>>,
        read_index: usize,
    }

    impl MockPort {
        fn new(read_data: Vec<Result<Vec<u8>, io::Error>>) -> Self {
            MockPort {
                read_data,
                read_index: 0,
            }
        }
    }

    impl Read for MockPort {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.read_index >= self.read_data.len() {
                return Ok(0);
            }

            match &self.read_data[self.read_index] {
                Ok(data) => {
                    let len = data.len();
                    buf[..len].copy_from_slice(data);
                    self.read_index += 1;
                    Ok(len)
                }
                Err(e) => {
                    // Cloniamo l'errore per poterlo restituire
                    let kind = e.kind();
                    self.read_index += 1;
                    Err(io::Error::new(kind, "mock error"))
                }
            }
        }
    }

    impl Write for MockPort {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_read_response_success() {
        let mock_port = MockPort::new(vec![Ok(vec![0xA0, 0x04, 0x01, 0x75, 0x00, 0xE6])]);
        let mut connector = Connector::new(
            mock_port,
            1,
            vec![30],
            (Spectrum::CHN, 920.125, 924.875),
            None,
        );

        let response = connector.read_response(&Command::GetWorkAntenna).unwrap();

        assert_eq!(response, CommandResult::GetWorkAntenna(Ok(1)));
    }

    #[test]
    fn test_read_response_empty() {
        let mock_port = MockPort::new(vec![]);
        let mut connector = Connector::new(
            mock_port,
            1,
            vec![30],
            (Spectrum::CHN, 920.125, 924.875),
            None,
        );

        let response = connector.read_response(&Command::GetWorkAntenna);
        assert!(response.is_err());

        // Compare the io::Error's kind instead of the error itself
        assert_eq!(response.unwrap_err().kind(), io::ErrorKind::Other);
    }

    #[test]
    fn test_read_response_would_block() {
        let mock_port = MockPort::new(vec![
            Err(io::Error::new(io::ErrorKind::WouldBlock, "would block")),
            Ok(vec![0xA0, 0x04, 0x01]),
        ]);
        let mut connector = Connector::new(
            mock_port,
            1,
            vec![30],
            (Spectrum::CHN, 920.125, 924.875),
            None,
        );

        let response = connector.read_response(&Command::GetWorkAntenna);

        assert!(response.is_err());

        // Compare the io::Error's kind instead of the error itself
        assert_eq!(response.unwrap_err().kind(), io::ErrorKind::Other);
    }

    #[test]
    fn test_read_response_error() {
        let mock_port = MockPort::new(vec![Err(io::Error::new(
            io::ErrorKind::Other,
            "other error",
        ))]);
        let mut connector = Connector::new(
            mock_port,
            1,
            vec![30],
            (Spectrum::CHN, 920.125, 924.875),
            None,
        );

        let result = connector.read_response(&Command::GetWorkAntenna);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other);
    }

    // --- Nuovi test per le funzioni pure di supporto ---

    #[test]
    fn test_core_build_fast_switching_antennas_filters_vswr_and_applies_stay() {
        // Antenne: due buone (<2.0), due da filtrare (>=2.0)
        let antennas = vec![(1, 1.5), (2, 2.0), (3, 0.99), (4, 2.5)];
        let cfg = core_build_fast_switching_antennas(antennas, 7);

        // Ci aspettiamo solo le antenne 1 e 3, con stay=7
        assert_eq!(cfg, vec![(1, 7), (3, 7)]);
    }

    #[test]
    fn test_core_build_fast_switching_antennas_empty_input() {
        let antennas: Vec<(u8, f64)> = vec![];
        let cfg = core_build_fast_switching_antennas(antennas, 3);
        assert!(cfg.is_empty());
    }

    #[test]
    fn test_core_build_fast_switching_antennas_all_filtered_out() {
        let antennas = vec![(1, 2.0), (2, 2.01), (3, 5.0)];
        let cfg = core_build_fast_switching_antennas(antennas, 9);
        assert!(cfg.is_empty());
    }

    #[test]
    fn test_core_map_get_rf_port_return_loss_ok_pushes_value() {
        let mut antennas: Vec<(u8, f64)> = Vec::new();
        let antenna_id = 5u8;
        let rs = CommandResult::GetRfPortReturnLoss(Ok(1.23));

        core_map_get_rf_port_return_loss(&mut antennas, antenna_id, rs);

        assert_eq!(antennas, vec![(5, 1.23)]);
    }

    #[test]
    fn test_core_map_get_rf_port_return_loss_err_does_not_push() {
        let mut antennas: Vec<(u8, f64)> = Vec::new();
        let antenna_id = 2u8;
        // Simuliamo un errore a livello di frame
        let frame_err = FrameError::InvalidChecksum;
        let rs = CommandResult::GetRfPortReturnLoss(Err(frame_err));

        core_map_get_rf_port_return_loss(&mut antennas, antenna_id, rs);

        // Nessun elemento aggiunto
        assert!(antennas.is_empty());
    }
}
