//! ESC/I-2 command protocol.
//!
//! Request  : 4-char command + "x%07X" payload length  (12 bytes) [+ payload]
//! Reply    : 64-byte header: 4-char command + "x%07X" data-block length,
//!            then header tokens ("#err", "#nrd", "#pst", "#pen", "#typ", ...)
//!            terminated by "#---"; followed by the data block.
//! Tokens   : "dNNN" 3-digit decimal, "iNNNNNNN" 7-digit decimal,
//!            "xHHHHHHH" 7-digit hex, "hHHH"+bytes (padded to 4) binary blob,
//!            anything else is a literal 4-char code.
//! Mode     : FS X (1C 58) enters control mode, FS Y (1C 59) inquiry mode;
//!            the scanner answers ACK (06). "FIN " leaves the mode.

use crate::transport::Transport;
use anyhow::{Result, anyhow, bail};
use std::fmt;

#[derive(Clone, PartialEq, Eq)]
pub enum Token {
    Code(String),
    Int(i64),
    Bytes(Vec<u8>),
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Token::Code(s) => write!(f, "{s:?}"),
            Token::Int(i) => write!(f, "{i}"),
            Token::Bytes(b) => write!(f, "<{} bytes>", b.len()),
        }
    }
}

impl Token {
    pub fn int(&self) -> Option<i64> {
        if let Token::Int(i) = self {
            Some(*i)
        } else {
            None
        }
    }
    pub fn code(&self) -> Option<&str> {
        if let Token::Code(s) = self {
            Some(s)
        } else {
            None
        }
    }
}

/// Split a byte stream into ESC/I-2 tokens.
pub fn tokenize(mut b: &[u8]) -> Vec<Token> {
    let mut out = Vec::new();
    while b.len() >= 4 {
        let t = &b[..4];
        let s = |r: &[u8]| String::from_utf8_lossy(r).trim().to_string();
        match t[0] {
            b'd' if t[1..4].iter().all(u8::is_ascii_digit) => {
                out.push(Token::Int(s(&t[1..4]).parse().unwrap_or(0)));
                b = &b[4..];
            }
            b'i' if b.len() >= 8 && b[1..8].iter().all(|c| c.is_ascii_digit() || *c == b'-') => {
                out.push(Token::Int(s(&b[1..8]).parse().unwrap_or(0)));
                b = &b[8..];
            }
            b'x' if b.len() >= 8 && b[1..8].iter().all(u8::is_ascii_hexdigit) => {
                out.push(Token::Int(
                    i64::from_str_radix(&s(&b[1..8]), 16).unwrap_or(0),
                ));
                b = &b[8..];
            }
            b'h' if t[1..4].iter().all(u8::is_ascii_hexdigit) => {
                let n = usize::from_str_radix(&s(&t[1..4]), 16).unwrap_or(0);
                let padded = n.div_ceil(4) * 4;
                let end = (4 + n).min(b.len());
                out.push(Token::Bytes(b[4..end].to_vec()));
                b = &b[(4 + padded).min(b.len())..];
            }
            _ => {
                out.push(Token::Code(String::from_utf8_lossy(t).to_string()));
                b = &b[4..];
            }
        }
    }
    out
}

/// A flat "#KEY value value ..." view of a token list.
#[derive(Debug, Default, Clone)]
pub struct Dict(pub Vec<(String, Vec<Token>)>);

impl Dict {
    pub fn from_tokens(tokens: Vec<Token>) -> Self {
        let mut d: Vec<(String, Vec<Token>)> = Vec::new();
        for t in tokens {
            match &t {
                Token::Code(c) if c.starts_with('#') => {
                    if c == "#---" {
                        break;
                    }
                    d.push((c.clone(), Vec::new()));
                }
                _ => {
                    if let Some(last) = d.last_mut() {
                        last.1.push(t);
                    }
                }
            }
        }
        Dict(d)
    }
    /// All values of `key`; repeated keys (the ES-60W sends one "#ADF" per item) are merged.
    pub fn get(&self, key: &str) -> Option<Vec<Token>> {
        let mut found = false;
        let mut out = Vec::new();
        for (k, v) in &self.0 {
            if k == key {
                found = true;
                out.extend(v.iter().cloned());
            }
        }
        found.then_some(out)
    }
    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
    /// For "#KEY SUB v1 v2 SUB2 ..." returns the tokens following SUB up to the next code.
    pub fn sub(&self, key: &str, sub: &str) -> Option<Vec<Token>> {
        let v = self.get(key)?;
        let i = v.iter().position(|t| t.code() == Some(sub))?;
        Some(
            v[i + 1..]
                .iter()
                .take_while(|t| !matches!(t, Token::Code(_)))
                .cloned()
                .collect(),
        )
    }
    pub fn has_code(&self, key: &str, code: &str) -> bool {
        self.get(key)
            .is_some_and(|v| v.iter().any(|t| t.code() == Some(code)))
    }
    pub fn first_code(&self, key: &str) -> Option<String> {
        self.get(key)?
            .iter()
            .find_map(|t| t.code().map(str::to_string))
    }
    pub fn first_int(&self, key: &str) -> Option<i64> {
        self.get(key)?.iter().find_map(|t| t.int())
    }
}

impl fmt::Display for Dict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (k, v) in &self.0 {
            write!(f, "  {k}")?;
            for t in v {
                match t {
                    Token::Code(c) => write!(f, " {c}")?,
                    Token::Int(i) => write!(f, " {i}")?,
                    Token::Bytes(b) if b.iter().all(|c| (32..127).contains(c)) => {
                        write!(f, " \"{}\"", String::from_utf8_lossy(b))?
                    }
                    Token::Bytes(b) => write!(f, " <{} bytes>", b.len())?,
                }
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

pub struct Reply {
    pub code: String,
    pub header: Dict,
    pub data: Vec<u8>,
}

impl Reply {
    pub fn data_dict(&self) -> Dict {
        Dict::from_tokens(tokenize(&self.data))
    }
}

/// Parameter payload builder ("#KEY" + values).
#[derive(Default)]
pub struct Params(Vec<u8>);

impl Params {
    pub fn key(&mut self, k: &str) -> &mut Self {
        self.code(k)
    }
    pub fn code(&mut self, c: &str) -> &mut Self {
        let mut b = c.as_bytes().to_vec();
        b.resize(4, b' ');
        self.0.extend_from_slice(&b[..4]);
        self
    }
    pub fn int(&mut self, v: i64) -> &mut Self {
        self.0.extend_from_slice(format!("i{v:07}").as_bytes());
        self
    }
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

pub fn describe_error(tokens: &[Token]) -> String {
    let codes: Vec<&str> = tokens.iter().filter_map(|t| t.code()).collect();
    let what = codes.get(1).copied().unwrap_or("").trim();
    let human = match what {
        "PE" => "no paper / document not inserted",
        "PJ" => "paper jam",
        "OPN" | "OPN!" => "cover open",
        "DFED" => "double feed detected",
        "LOCK" => "transport lock engaged",
        "PES" => "paper end sensor",
        "BTLO" | "LOW" => "battery low",
        "ERR" => "general hardware error",
        "" => "unknown error",
        _ => "",
    };
    if human.is_empty() {
        codes.join(" ")
    } else {
        format!("{} ({human})", codes.join(" "))
    }
}

pub struct Esci2 {
    pub t: Box<dyn Transport>,
    in_control: bool,
}

impl Esci2 {
    pub fn new(t: Box<dyn Transport>) -> Self {
        Esci2 {
            t,
            in_control: false,
        }
    }

    fn fs(&mut self, c: u8) -> Result<()> {
        self.t.write(&[0x1C, c], 1)?;
        let a = self.t.read(1)?;
        if a[0] != 0x06 {
            bail!("scanner refused FS {} (got {:#04x})", c as char, a[0]);
        }
        Ok(())
    }

    /// Enter ESC/I-2 control mode (FS X).
    pub fn enter_control(&mut self) -> Result<()> {
        if self.in_control {
            return Ok(());
        }
        if let Err(e) = self.fs(b'X') {
            // A previous session may have been interrupted while the scanner was still
            // in control mode or mid-transfer: cancel/finish it and try again.
            log::warn!("{e}; resetting scanner session");
            self.t.resync();
            for cmd in [b"CAN ", b"FIN "] {
                if self.send_request(cmd, None).is_ok() {
                    let _ = self.receive_reply();
                }
                self.t.resync();
            }
            self.fs(b'X')?;
        }
        self.in_control = true;
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        if self.in_control {
            self.in_control = false;
            self.request(b"FIN ", None)?;
            if self.t.is_network() {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
        Ok(())
    }

    fn send_request(&mut self, code: &[u8; 4], payload: Option<&[u8]>) -> Result<()> {
        let len = payload.map_or(0, |p| p.len());
        let mut h = code.to_vec();
        h.extend_from_slice(format!("x{len:07X}").as_bytes());
        match payload {
            Some(p) if !p.is_empty() => {
                self.t.write(&h, 0)?;
                self.t.write(p, 64)?;
            }
            _ => self.t.write(&h, 64)?,
        }
        Ok(())
    }

    fn receive_reply(&mut self) -> Result<Reply> {
        let h = self.t.read(64)?;
        let code = String::from_utf8_lossy(&h[0..4]).to_string();
        if h[4] != b'x' {
            bail!(
                "malformed reply header {}",
                crate::transport::hex_preview(&h)
            );
        }
        let len = usize::from_str_radix(std::str::from_utf8(&h[5..12])?, 16)?;
        let header = Dict::from_tokens(tokenize(&h[12..]));
        let data = if len > 0 {
            self.t.read(len)?
        } else {
            Vec::new()
        };
        log::debug!("<< {code} data={len} {:?}", header.0);
        Ok(Reply { code, header, data })
    }

    /// Send a command and receive its reply, retrying while the scanner is busy or warming up.
    pub fn request(&mut self, code: &[u8; 4], payload: Option<&[u8]>) -> Result<Reply> {
        log::debug!(
            ">> {} {}",
            String::from_utf8_lossy(code),
            payload.map_or(0, |p| p.len())
        );
        let mut tries = 0;
        loop {
            self.send_request(code, payload)?;
            let r = self.receive_reply()?;
            if r.code.as_bytes() != code {
                // After a page ends ("#pen") the ES-60W answers the *next* command once with a
                // final empty "IMG " reply and drops that command; just send it again.
                if r.code == "IMG " && r.data.is_empty() && code != b"IMG " && tries < 5 {
                    log::debug!(
                        "discarding trailing IMG reply, resending {}",
                        String::from_utf8_lossy(code)
                    );
                    tries += 1;
                    continue;
                }
                if r.code == "INVD" {
                    bail!(
                        "scanner rejected {} in its current state",
                        String::from_utf8_lossy(code)
                    );
                }
                bail!(
                    "reply {:?} does not match request {:?}",
                    r.code,
                    String::from_utf8_lossy(code)
                );
            }
            if let Some(e) = r.header.get("#err") {
                bail!("scanner error: {}", describe_error(&e));
            }
            match r.header.first_code("#nrd").as_deref().map(str::trim) {
                Some("BUSY") | Some("WUP") => {
                    tries += 1;
                    if tries == 1 {
                        log::info!("scanner is busy / warming up, waiting...");
                    }
                    if tries > 600 {
                        bail!("scanner stayed busy");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    continue;
                }
                Some("RSVD") => bail!("scanner is reserved by another host"),
                Some("AFEN") => bail!("scanner requires user authentication (not supported)"),
                _ => {}
            }
            return Ok(r);
        }
    }

    pub fn info(&mut self) -> Result<Dict> {
        Ok(self.request(b"INFO", None)?.data_dict())
    }
    pub fn capabilities(&mut self) -> Result<Dict> {
        Ok(self.request(b"CAPA", None)?.data_dict())
    }
    pub fn status(&mut self) -> Result<Dict> {
        Ok(self.request(b"STAT", None)?.data_dict())
    }
    pub fn set_parameters(&mut self, p: &Params) -> Result<()> {
        let r = self.request(b"PARA", Some(p.bytes()))?;
        match r.header.first_code("#par").as_deref().map(str::trim) {
            Some("OK") | None => Ok(()),
            Some(other) => Err(anyhow!(
                "scanner rejected parameters ({other}); sent: {}",
                String::from_utf8_lossy(p.bytes())
            )),
        }
    }
    pub fn start(&mut self) -> Result<()> {
        self.request(b"TRDT", None).map(|_| ())
    }
    pub fn image(&mut self) -> Result<Reply> {
        self.request(b"IMG ", None)
    }
    pub fn cancel(&mut self) -> Result<()> {
        self.request(b"CAN ", None).map(|_| ())
    }

    /// Arm (or disarm) the scanner's button for push-scan while the host is waiting.
    pub fn panel_ready(&mut self, on: bool) -> Result<()> {
        self.enter_control()?;
        self.request(b"SRDY", Some(if on { b"#ON " } else { b"#OFF" }))
            .map(|_| ())
    }

    /// Mechanical control, e.g. `#ADFCLEN` (cleaning cycle) or `#ADFCALB` (calibration).
    pub fn mechanical(&mut self, payload: &[u8]) -> Result<Reply> {
        self.enter_control()?;
        self.request(b"MECH", Some(payload))
    }
}

impl Drop for Esci2 {
    fn drop(&mut self) {
        let _ = self.finish();
        self.t.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_all_value_kinds() {
        let t = tokenize(b"#ADFTYPEPAGEAREAi0000850i0001400#RSMd300x00000FFh003abc\0#---");
        assert_eq!(
            t,
            vec![
                Token::Code("#ADF".into()),
                Token::Code("TYPE".into()),
                Token::Code("PAGE".into()),
                Token::Code("AREA".into()),
                Token::Int(850),
                Token::Int(1400),
                Token::Code("#RSM".into()),
                Token::Int(300),
                Token::Int(255),
                Token::Bytes(b"abc".to_vec()),
                Token::Code("#---".into()),
            ]
        );
        let d = Dict::from_tokens(t);
        assert_eq!(
            d.sub("#ADF", "AREA").unwrap(),
            vec![Token::Int(850), Token::Int(1400)]
        );
        assert!(d.has_code("#ADF", "PAGE"));
    }

    #[test]
    fn params_encoding() {
        let mut p = Params::default();
        p.key("#COL")
            .code("C024")
            .key("#RSM")
            .int(300)
            .key("#FMT")
            .code("RAW");
        assert_eq!(p.bytes(), b"#COLC024#RSMi0000300#FMTRAW ");
    }
}
