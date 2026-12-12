#[derive(Default)]
pub struct Reader {
    header: [u8; 4],
    header_used: usize,
    extended: bool,
    expected: Option<usize>,
    used: usize,
    opcode: u8,
}
#[derive(Debug, PartialEq)]
pub struct Frame {
    pub opcode: u8,
    pub len: usize,
}
impl Reader {
    pub fn target<'a>(&'a mut self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], &'static str> {
        if let Some(len) = self.expected {
            if len > buffer.len() {
                return Err("WebSocket frame too large");
            }
            Ok(&mut buffer[self.used..len])
        } else {
            let need = if self.extended { 4 } else { 2 };
            Ok(&mut self.header[self.header_used..need])
        }
    }
    pub fn advance(
        &mut self,
        count: usize,
        capacity: usize,
    ) -> Result<Option<Frame>, &'static str> {
        if let Some(len) = self.expected {
            if count > len - self.used {
                return Err("WebSocket payload overflow");
            }
            self.used += count;
            if self.used == len {
                return Ok(Some(self.finish(len)));
            }
            return Ok(None);
        }
        let need = if self.extended { 4 } else { 2 };
        if count > need - self.header_used {
            return Err("WebSocket header overflow");
        }
        self.header_used += count;
        if self.header_used < need {
            return Ok(None);
        }
        if self.header[0] & 0xf0 != 0x80 || self.header[1] & 0x80 != 0 {
            return Err("unsupported WebSocket flags");
        }
        self.opcode = self.header[0] & 15;
        if !matches!(self.opcode, 2 | 8 | 9 | 10) {
            return Err("unsupported WebSocket opcode");
        }
        let len = match self.header[1] {
            126 if !self.extended => {
                self.extended = true;
                return Ok(None);
            }
            126 => usize::from(u16::from_be_bytes([self.header[2], self.header[3]])),
            127 => return Err("WebSocket frame too large"),
            len => usize::from(len),
        };
        if len > capacity || (self.opcode >= 8 && len > 125) {
            return Err("WebSocket frame too large");
        }
        if len == 0 {
            return Ok(Some(self.finish(0)));
        }
        self.expected = Some(len);
        Ok(None)
    }
    fn finish(&mut self, len: usize) -> Frame {
        let frame = Frame {
            opcode: self.opcode,
            len,
        };
        *self = Self::default();
        frame
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn feed(rx: &mut Reader, buffer: &mut [u8], source: &[u8]) -> Option<Frame> {
        let mut pos = 0;
        let mut complete = None;
        while pos < source.len() {
            let target = rx.target(buffer).unwrap();
            let n = target.len().min(source.len() - pos);
            target[..n].copy_from_slice(&source[pos..pos + n]);
            pos += n;
            complete = rx.advance(n, buffer.len()).unwrap();
        }
        complete
    }
    #[test]
    fn partial_read_survives_unrelated_send() {
        let mut rx = Reader::default();
        let mut buffer = [0; 16];
        assert_eq!(feed(&mut rx, &mut buffer, &[0x82, 4, 1, 2]), None);
        let mut tx = [9; 16];
        tx.fill(7);
        assert_eq!(
            feed(&mut rx, &mut buffer, &[3, 4]),
            Some(Frame { opcode: 2, len: 4 })
        );
        assert_eq!(&buffer[..4], &[1, 2, 3, 4]);
    }
    #[test]
    fn extended_header_can_arrive_one_byte_at_a_time() {
        let mut rx = Reader::default();
        let mut buffer = [0; 256];
        for byte in [0x82, 126, 0, 128] {
            assert_eq!(feed(&mut rx, &mut buffer, &[byte]), None);
        }
        assert_eq!(
            feed(&mut rx, &mut buffer, &[4; 128]),
            Some(Frame {
                opcode: 2,
                len: 128
            })
        );
    }
    #[test]
    fn control_frame_does_not_poison_next_audio_frame() {
        let mut rx = Reader::default();
        let mut buffer = [0; 16];
        assert_eq!(
            feed(&mut rx, &mut buffer, &[0x89, 0]),
            Some(Frame { opcode: 9, len: 0 })
        );
        assert_eq!(
            feed(&mut rx, &mut buffer, &[0x82, 1, 42]),
            Some(Frame { opcode: 2, len: 1 })
        );
        assert_eq!(buffer[0], 42);
    }
    #[test]
    fn invalid_frame_is_rejected() {
        let mut rx = Reader::default();
        let mut buffer = [0; 16];
        rx.target(&mut buffer)
            .unwrap()
            .copy_from_slice(&[0x82, 0x81]);
        assert!(rx.advance(2, 16).is_err());
    }
}
