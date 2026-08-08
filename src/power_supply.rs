use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// 電源制御エラー
#[derive(Debug)]
pub enum PowerSupplyError {
    /// 接続エラー
    ConnectionError(std::io::Error),
    /// 通信エラー
    CommunicationError(std::io::Error),
    /// パースエラー
    ParseError(String),
    /// その他のエラー
    Other(String),
}

impl std::fmt::Display for PowerSupplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PowerSupplyError::ConnectionError(e) => write!(f, "Connection error: {}", e),
            PowerSupplyError::CommunicationError(e) => write!(f, "Communication error: {}", e),
            PowerSupplyError::ParseError(msg) => write!(f, "Parse error: {}", msg),
            PowerSupplyError::Other(msg) => write!(f, "Error: {}", msg),
        }
    }
}

impl std::error::Error for PowerSupplyError {}

impl From<std::io::Error> for PowerSupplyError {
    fn from(err: std::io::Error) -> Self {
        PowerSupplyError::CommunicationError(err)
    }
}

/// Kikusui SPS 安定化電源
pub struct PowerSupply {
    /// 識別ID（管理用）
    pub id: String,
    /// TCPストリーム
    stream: TcpStream,
    /// デバイス識別情報
    pub device_id: String,
}

/// QUEStionable コンディションレジスタのビット割り当て。
/// OVP がトリップすると bit0、OCP がトリップすると bit1 が立つ。
const QUES_BIT_OV: u32 = 1 << 0;
const QUES_BIT_OC: u32 = 1 << 1;

impl PowerSupply {
    /// 新しい電源接続を作成
    ///
    /// # Arguments
    /// * `id` - この電源の識別ID（例: "PSU1", "PSU2"）
    /// * `host` - ホスト名またはIPアドレス
    /// * `port` - ポート番号
    ///
    pub fn new(id: &str, host: &str, port: u16) -> Result<Self, PowerSupplyError> {
        Self::with_connect_timeout(id, host, port, Duration::from_secs(3))
    }

    /// 接続タイムアウトを指定して接続する。
    ///
    /// `TcpStream::connect` には接続タイムアウトが無く、電源の電源断や
    /// LAN 抜けの際に OS 既定（環境によっては 75 秒以上）まで戻らない。
    /// 呼び出し元が単一スレッドのループだと、その間ずっと固まってしまうため、
    /// アドレスを解決したうえで `connect_timeout` を使う。
    pub fn with_connect_timeout(
        id: &str,
        host: &str,
        port: u16,
        connect_timeout: Duration,
    ) -> Result<Self, PowerSupplyError> {
        // 解決したアドレスを順に試す。ホスト名が IPv6/IPv4 の両方に
        // 解決される場合（"localhost" など）、最初の1つだけを試すと
        // 相手が片方でしか待ち受けていないときに接続できない。
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .map_err(PowerSupplyError::ConnectionError)?
            .collect();
        if addrs.is_empty() {
            // 名前解決の失敗も「繋がらない」の一種。Other にすると
            // 呼び出し側が ConnectionError だけを見て接続失敗を判定したときに
            // 取りこぼすため、種別を揃えておく。
            return Err(PowerSupplyError::ConnectionError(std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                format!("アドレスを解決できません: {}:{}", host, port),
            )));
        }
        let mut last_err = None;
        let mut stream = None;
        for addr in &addrs {
            match TcpStream::connect_timeout(addr, connect_timeout) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let mut stream = match stream {
            Some(s) => s,
            None => {
                return Err(PowerSupplyError::ConnectionError(last_err.unwrap_or_else(
                    || std::io::Error::new(std::io::ErrorKind::Other, "接続できません"),
                )))
            }
        };

        // タイムアウト設定
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;

        // デバイスIDを取得
        stream.write_all(b"*IDN?\r\n")?;
        let device_id = Self::read_line(&mut stream)?.trim().to_string();

        Ok(PowerSupply {
            id: id.to_string(),
            stream,
            device_id,
        })
    }

    /// 応答を改行まで読み切る。
    ///
    /// 1回の `read` で済ませると、TCP がパケットを分割した際に
    /// 応答の途中までを1つの返事とみなしてしまう。
    /// たとえば `11.9987\r\n` が `11.99` と `87\r\n` に割れると、
    /// 前半がもっともらしい測定値として記録され、残りが次の問い合わせの
    /// 答えとして読まれて以後ずっと1つずれる。エラーにならないので
    /// 気づけない。必ず行末まで読む。
    fn read_line(stream: &mut TcpStream) -> Result<String, PowerSupplyError> {
        let mut out = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        loop {
            let n = stream.read(&mut byte)?;
            if n == 0 {
                return Err(PowerSupplyError::CommunicationError(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "応答の途中で接続が閉じられました",
                )));
            }
            if byte[0] == b'\n' {
                break;
            }
            out.push(byte[0]);
            // 想定外に長い応答で無限に読み続けないための保険
            if out.len() > 4096 {
                return Err(PowerSupplyError::ParseError(
                    "応答が長すぎます（改行が見つかりません）".to_string(),
                ));
            }
        }
        // 厳密にUTF-8として解釈すると、ベンダ独自の文字が混じる *IDN? 応答で
        // 接続そのものが失敗する。値のパースは呼び出し側で行うので、
        // ここでは読めた分をそのまま返す。
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// クエリを送信してf64を返す共通ヘルパー
    fn query_f64(&mut self, cmd: &[u8]) -> Result<f64, PowerSupplyError> {
        self.stream.write_all(cmd)?;
        let line = Self::read_line(&mut self.stream)?;
        let s = line.trim();
        s.parse::<f64>()
            .map_err(|e| PowerSupplyError::ParseError(format!("Failed to parse '{}': {}", s, e)))
    }

    /// 出力をONにする
    pub fn output_on(&mut self) -> Result<(), PowerSupplyError> {
        self.stream.write_all(b"OUTP 1\r\n")?;
        Ok(())
    }

    /// 出力をOFFにする
    pub fn output_off(&mut self) -> Result<(), PowerSupplyError> {
        self.stream.write_all(b"OUTP 0\r\n")?;
        Ok(())
    }

    /// 電圧を測定
    pub fn measure_voltage(&mut self) -> Result<f64, PowerSupplyError> {
        self.query_f64(b"MEAS:VOLT?\r\n")
    }

    /// 電流を測定
    pub fn measure_current(&mut self) -> Result<f64, PowerSupplyError> {
        self.query_f64(b"MEAS:CURR?\r\n")
    }

    /// 電圧設定値をセット
    pub fn set_voltage(&mut self, v: f64) -> Result<(), PowerSupplyError> {
        let cmd = format!("VOLT {:.4}\r\n", v);
        self.stream.write_all(cmd.as_bytes())?;
        Ok(())
    }

    /// 電流制限値をセット
    pub fn set_current(&mut self, a: f64) -> Result<(), PowerSupplyError> {
        let cmd = format!("CURR {:.4}\r\n", a);
        self.stream.write_all(cmd.as_bytes())?;
        Ok(())
    }

    /// OVP（過電圧保護）設定値をセット
    pub fn set_ov(&mut self, v: f64) -> Result<(), PowerSupplyError> {
        let cmd = format!("VOLT:PROT {:.4}\r\n", v);
        self.stream.write_all(cmd.as_bytes())?;
        Ok(())
    }

    /// OCP（過電流保護）設定値をセット
    pub fn set_oc(&mut self, a: f64) -> Result<(), PowerSupplyError> {
        let cmd = format!("CURR:PROT {:.4}\r\n", a);
        self.stream.write_all(cmd.as_bytes())?;
        Ok(())
    }

    /// 電圧設定値を読み取る
    pub fn get_set_voltage(&mut self) -> Result<f64, PowerSupplyError> {
        self.query_f64(b"VOLT?\r\n")
    }

    /// 電流制限値を読み取る
    pub fn get_set_current(&mut self) -> Result<f64, PowerSupplyError> {
        self.query_f64(b"CURR?\r\n")
    }

    /// OVP（過電圧保護）設定値を読み取る
    pub fn get_ov(&mut self) -> Result<f64, PowerSupplyError> {
        self.query_f64(b"VOLT:PROT?\r\n")
    }

    /// OCP（過電流保護）設定値を読み取る
    pub fn get_oc(&mut self) -> Result<f64, PowerSupplyError> {
        self.query_f64(b"CURR:PROT?\r\n")
    }

    /// OVP（過電圧保護）がトリップしているか確認（true: トリップ中）
    pub fn is_ov_tripped(&mut self) -> Result<bool, PowerSupplyError> {
        Ok(self.questionable_condition()? & QUES_BIT_OV != 0)
    }

    /// OCP（過電流保護）がトリップしているか確認（true: トリップ中）
    pub fn is_oc_tripped(&mut self) -> Result<bool, PowerSupplyError> {
        Ok(self.questionable_condition()? & QUES_BIT_OC != 0)
    }

    /// 保護の状態をまとめて読む（QUEStionable コンディションレジスタ）。
    ///
    /// PMX35-3A は `VOLT:PROT:TRIP?` / `CURR:PROT:TRIP?` に応答しない
    /// （`SYST:ERR?` が `-113,"Undefined header"` を返す）。実機で確認済み。
    /// 送っても返事が来ないため読み取りタイムアウトまで待たされ、
    /// 定期測定がまるごと締切に間に合わなくなる。
    /// このレジスタなら1回の問い合わせで OV と OC の両方が分かる。
    pub fn questionable_condition(&mut self) -> Result<u32, PowerSupplyError> {
        let v = self.query_f64(b"STAT:QUES:COND?\r\n")?;
        Ok(v as u32)
    }

    /// OVP（過電圧保護）トリップ状態をクリア
    ///
    /// PMX には OVP と OCP を個別に解除するコマンドが無く、
    /// `OUTP:PROT:CLE` でまとめて解除する。
    pub fn clear_ov(&mut self) -> Result<(), PowerSupplyError> {
        self.clear_protection()
    }

    /// OCP（過電流保護）トリップ状態をクリア
    ///
    /// 実体は [`clear_protection`] と同じ。
    pub fn clear_oc(&mut self) -> Result<(), PowerSupplyError> {
        self.clear_protection()
    }

    /// 保護のトリップ状態を解除する（OVP・OCP まとめて）
    pub fn clear_protection(&mut self) -> Result<(), PowerSupplyError> {
        self.stream.write_all(b"OUTP:PROT:CLE\r\n")?;
        Ok(())
    }

    /// 出力状態を取得（true: ON, false: OFF）
    pub fn get_output_state(&mut self) -> Result<bool, PowerSupplyError> {
        let v = self.query_f64(b"OUTP?\r\n")?;
        Ok(v != 0.0)
    }

    /// デバイスIDを取得
    pub fn get_device_id(&self) -> &str {
        &self.device_id
    }

    /// 識別IDを取得
    pub fn get_id(&self) -> &str {
        &self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 実機テストの接続先。環境変数で指定する。
    ///
    ///     KIKUSUI_TEST_HOST=169.254.9.175 cargo test
    ///
    /// 指定が無ければ実機テストは**素通りする**。
    /// アドレスを直接書いておくと、電源が繋がっていない場所で
    /// `cargo test` が必ず落ち、他の試験の成否が見えなくなる。
    /// AutoIP ではアドレスが変わるので、書き換え忘れも起きる。
    const TEST_PORT: u16 = 5025;
    const TEST_ID: &str = "PSU1";

    fn test_host() -> Option<String> {
        std::env::var("KIKUSUI_TEST_HOST").ok().filter(|s| !s.is_empty())
    }

    /// 実機が指定されていなければ None を返す。呼び出し側はそこで終える。
    fn connect_or_skip() -> Option<PowerSupply> {
        let host = test_host()?;
        let port = std::env::var("KIKUSUI_TEST_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(TEST_PORT);
        Some(
            PowerSupply::new(TEST_ID, &host, port)
                .expect("電源への接続に失敗しました。ホスト・ポートを確認してください。"),
        )
    }

    // --- 実機テスト ---
    #[test]
    fn test_hw_connection_and_device_id() {
        let Some(psu) = connect_or_skip() else { return };
        assert_eq!(psu.get_id(), TEST_ID);
        // デバイスIDが空でないことを確認
        assert!(!psu.get_device_id().is_empty());
        println!("device_id: {}", psu.get_device_id());
    }

    #[test]
    fn test_hw_output_on_off() {
        let Some(mut psu) = connect_or_skip() else { return };
        psu.output_on().expect("output_on failed");
        std::thread::sleep(std::time::Duration::from_millis(5000));
        psu.output_off().expect("output_off failed");
    }

    #[test]
    fn test_hw_get_output_state() {
        let Some(mut psu) = connect_or_skip() else { return };

        psu.output_on().expect("output_on failed");
        std::thread::sleep(std::time::Duration::from_millis(2000));
        let state = psu.get_output_state().expect("get_output_state failed");
        println!("出力状態（ON後）: {}", state);
        assert!(state, "output_on後にOFFが返った");

        psu.output_off().expect("output_off failed");
        std::thread::sleep(std::time::Duration::from_millis(2000));
        let state = psu.get_output_state().expect("get_output_state failed");
        println!("出力状態（OFF後）: {}", state);
        assert!(!state, "output_off後にONが返った");
    }

    #[test]
    fn test_hw_measure_voltage() {
        let Some(mut psu) = connect_or_skip() else { return };
        let v = psu.measure_voltage().expect("measure_voltage failed");
        println!("電圧: {} V", v);
    }

    #[test]
    fn test_hw_measure_current() {
        let Some(mut psu) = connect_or_skip() else { return };
        let a = psu.measure_current().expect("measure_current failed");
        println!("電流: {} A", a);
    }

    #[test]
    fn test_hw_set_voltage() {
        let Some(mut psu) = connect_or_skip() else { return };
        let set_voltage = 2.0;
        psu.set_voltage(set_voltage).expect("set_voltage failed");
        let v = psu.get_set_voltage().expect("get_set_voltage failed");
        println!("電圧設定値: {} V", v);
        assert!((v - set_voltage).abs() < 0.01, "電圧設定値が一致しない: {}", v);
    }

    #[test]
    fn test_hw_set_current() {
        let Some(mut psu) = connect_or_skip() else { return };
        let set_current = 0.5;
        psu.set_current(set_current).expect("set_current failed");
        let a = psu.get_set_current().expect("get_set_current failed");
        println!("電流設定値: {} A", a);
        assert!((a - set_current).abs() < 0.001, "電流設定値が一致しない: {}", a);
    }

    #[test]
    fn test_hw_set_ov() {
        let set_ov = 10.0;
        let Some(mut psu) = connect_or_skip() else { return };
        psu.set_ov(set_ov).expect("set_ov failed");
        let v = psu.get_ov().expect("get_ov failed");
        println!("OVP設定値: {} V", v);
        assert!((v - set_ov).abs() < 0.01, "OVP設定値が一致しない: {}", v);
    }

    #[test]
    fn test_hw_set_oc() {
        let set_oc = 3.0;
        let Some(mut psu) = connect_or_skip() else { return };
        psu.set_oc(set_oc).expect("set_oc failed");
        let a = psu.get_oc().expect("get_oc failed");
        println!("OCP設定値: {} A", a);
        assert!((a - set_oc).abs() < 0.001, "OCP設定値が一致しない: {}", a);
    }

    #[test]
    fn test_hw_is_ov_tripped() {
        let Some(mut psu) = connect_or_skip() else { return };
        let tripped = psu.is_ov_tripped().expect("is_ov_tripped failed");
        println!("OVPトリップ状態: {}", tripped);
    }

    #[test]
    fn test_hw_is_oc_tripped() {
        let Some(mut psu) = connect_or_skip() else { return };
        let tripped = psu.is_oc_tripped().expect("is_oc_tripped failed");
        println!("OCPトリップ状態: {}", tripped);
    }

    #[test]
    fn test_hw_clear_ov() {
        let Some(mut psu) = connect_or_skip() else { return };
        psu.clear_ov().expect("clear_ov failed");
        let tripped = psu.is_ov_tripped().expect("is_ov_tripped failed");
        println!("OVPクリア後トリップ状態: {}", tripped);
        assert!(!tripped, "clear_ov後もOVPがトリップしたまま");
    }

    #[test]
    fn test_hw_clear_oc() {
        let Some(mut psu) = connect_or_skip() else { return };
        psu.clear_oc().expect("clear_oc failed");
        let tripped = psu.is_oc_tripped().expect("is_oc_tripped failed");
        println!("OCPクリア後トリップ状態: {}", tripped);
        assert!(!tripped, "clear_oc後もOCPがトリップしたまま");
    }

}
