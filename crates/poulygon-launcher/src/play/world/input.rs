//! Console text and mode controls.
use super::*;

impl Game {
    pub(super) fn console_input(&mut self, network: &NetworkHandle<()>, millis: u64) -> Result<()> {
        let Some(display) = self.display.as_mut() else {
            return Ok(());
        };
        if self
            .input
            .as_ref()
            .is_some_and(|input| input.escape_pressed)
            && self.ui.chat_focused()
        {
            self.ui.close_chat();
        }
        let mut bytes = [0_u8; 256];
        loop {
            let count = display.read_input(&mut bytes).map_err(anyhow::Error::msg)?;
            if count == 0 {
                break;
            }
            for &byte in &bytes[..count] {
                if self.escape_sequence == 2 {
                    if (b'@'..=b'~').contains(&byte) {
                        self.escape_sequence = 0;
                        if self.ui.chat_focused() {
                            match byte {
                                b'D' => self.ui.move_chat_cursor_left(),
                                b'C' => self.ui.move_chat_cursor_right(),
                                _ => {}
                            }
                        }
                    }
                    continue;
                }
                if self.escape_sequence == 1 {
                    self.escape_sequence = 0;
                    if byte == b'[' || byte == b'O' {
                        self.escape_sequence = 2;
                        continue;
                    }
                }
                if byte == 27 {
                    self.escape_sequence = 1;
                    self.text_bytes.clear();
                    continue;
                }
                if !self.ui.chat_focused() {
                    if byte == b'g' || byte == b'G' {
                        self.gear.toggle(&mut self.player);
                        self.observer.enabled = self.gear.enabled;
                        self.resume_survival = self.gear.enabled;
                    }
                    if byte == b'b' || byte == b'B' {
                        self.movement.retaliation.enabled = !self.movement.retaliation.enabled;
                        self.movement.retaliation.clear();
                        tracing::info!(
                            enabled = self.movement.retaliation.enabled,
                            "Automatic defense toggled"
                        );
                    }
                    if byte == b'o' || byte == b'O' {
                        let enabled = !self.observer.enabled;
                        if !enabled {
                            self.resume_survival = self.gear.enabled;
                            if self.gear.enabled {
                                self.gear.toggle(&mut self.player);
                            }
                        } else if self.resume_survival && !self.gear.enabled {
                            self.gear.toggle(&mut self.player);
                        }
                        self.observer = crate::play::observer::Observer::new(enabled);
                        self.progress.restore_routes(&mut self.observer);
                        tracing::info!(enabled = self.observer.enabled, "Observer toggled");
                    }
                    if (byte == b'r' || byte == b'R') && self.life.dead() {
                        self.life.manual_respawn = true;
                    }
                    if byte == b't' || byte == b'T' || byte == b'/' {
                        self.ui.open_chat(&mut self.player);
                        if byte == b'/' {
                            let _ = self.ui.insert_chat_text("/");
                        }
                    }
                    continue;
                }
                match byte {
                    b'\r' | b'\n' => {
                        if !self.ui.chat_editor().as_str().trim().is_empty() {
                            match self.ui.queue_chat_send(millis) {
                                Ok(_) => {
                                    self.ui.close_chat();
                                    self.text_error.clear();
                                }
                                Err(e) => self.text_error = format!("Chat not sent: {e:?}"),
                            }
                        } else {
                            self.ui.close_chat();
                        }
                    }
                    8 | 127 => {
                        self.ui.backspace_chat_text();
                        self.text_bytes.clear();
                    }
                    0..=31 => {}
                    _ => {
                        self.text_bytes.push(byte);
                        match std::str::from_utf8(&self.text_bytes) {
                            Ok(text) => {
                                if let Err(e) = self.ui.insert_chat_text(text) {
                                    self.text_error = format!("Chat: {e:?}");
                                }
                                self.text_bytes.clear();
                            }
                            Err(e) if e.error_len().is_some() => self.text_bytes.clear(),
                            Err(_) => {}
                        }
                    }
                }
            }
        }
        match client_ui::ui_runtime::flush_chat_sends(
            &mut self.ui,
            client_runtime::ingress::OUTBOUND_SEND_BUDGET_PER_FRAME,
            |session, sequence, transfer, packet| {
                network.send_chat_packet(session, sequence, transfer, packet)
            },
        ) {
            Ok(_)
            | Err(client_ui::ui_runtime::ChatFlushError::Transport(
                client_session::PacketSendError::Full(_),
            )) => {}
            Err(error) => anyhow::bail!("Chat delivery stopped: {error:?}"),
        }
        Ok(())
    }
}
