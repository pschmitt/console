//! The RDP text clipboard channel. Terminal input is supplied explicitly.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use ironrdp::cliprdr::CliprdrClient;
use ironrdp::cliprdr::backend::CliprdrBackend;
use ironrdp::cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
    FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId,
    OwnedFormatDataResponse,
};
use ironrdp::core::impl_as_any;
use ironrdp::session::ActiveStage;

const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
const MAX_TEXT: usize = 64 * 1024;

pub(super) enum Event {
    InitialFormats,
    Accepted(bool),
    RemoteFormats(bool),
    Request(ClipboardFormatId),
    Response(Option<String>),
}

#[derive(Default)]
pub(super) struct Clipboard {
    events: Arc<Mutex<Vec<Event>>>,
    local: Option<String>,
    pending: Option<String>,
    ready: bool,
    advertising: bool,
    remote_pending: bool,
    remote_changed: Option<bool>,
}

pub(super) struct Changes {
    pub frames: Vec<Vec<u8>>,
    pub text: Option<String>,
    pub paste: bool,
}

impl Clipboard {
    pub fn channel(&self) -> CliprdrClient {
        CliprdrClient::new(Box::new(Callbacks(self.events.clone())))
    }

    #[cfg(test)]
    pub fn server_channel(&self) -> ironrdp::cliprdr::CliprdrServer {
        ironrdp::cliprdr::CliprdrServer::new(Box::new(Callbacks(self.events.clone())))
    }

    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    pub fn queue(&mut self, text: String) {
        if text.len() <= MAX_TEXT && !text.contains('\0') {
            // RDP applications expect Windows line endings in CF_UNICODETEXT.
            self.pending = Some(text.replace("\r\n", "\n").replace('\n', "\r\n"));
        }
    }

    pub fn flush(&mut self, stage: &mut ActiveStage) -> Result<Changes> {
        let mut changes = Changes {
            frames: Vec::new(),
            text: None,
            paste: false,
        };
        let events = self.take_events();
        let Some(channel) = stage.get_svc_processor_mut::<CliprdrClient>() else {
            return Ok(changes);
        };
        let mut messages = Vec::new();
        for event in events {
            match event {
                Event::InitialFormats => messages.push(channel.initiate_copy(&[])?),
                Event::Accepted(accepted) => {
                    self.ready |= accepted;
                    if std::mem::take(&mut self.advertising) {
                        changes.paste = accepted;
                        if !accepted {
                            self.local = None;
                        }
                    }
                }
                Event::RemoteFormats(has_text) => {
                    self.remote_changed = Some(has_text);
                    self.local = None;
                }
                Event::Request(format) => {
                    let response = match (format == TEXT, &self.local) {
                        (true, Some(text)) => OwnedFormatDataResponse::new_data(
                            text.encode_utf16()
                                .chain([0])
                                .flat_map(u16::to_le_bytes)
                                .collect::<Vec<_>>(),
                        ),
                        _ => OwnedFormatDataResponse::new_error(),
                    };
                    messages.push(channel.submit_format_data(response)?);
                }
                Event::Response(text) if self.remote_pending => {
                    self.remote_pending = false;
                    if self.remote_changed.is_none() {
                        changes.text = text;
                    }
                }
                Event::Response(_) => {}
            }
        }
        if self.ready && !self.remote_pending && self.remote_changed.take() == Some(true) {
            messages.push(channel.initiate_paste(TEXT)?);
            self.remote_pending = true;
        }
        // Serialize advertisements so that an acknowledgement always belongs
        // to the paste we are waiting to deliver.
        if self.ready
            && !self.advertising
            && !changes.paste
            && let Some(text) = self.pending.take()
        {
            self.local = Some(text);
            self.advertising = true;
            messages.push(channel.initiate_copy(&[ClipboardFormat::new(TEXT)])?);
        }
        for message in messages {
            changes.frames.push(
                stage
                    .process_svc_processor_messages(message)
                    .map_err(|_| anyhow!("RDP clipboard message could not be encoded"))?,
            );
        }
        Ok(changes)
    }
}

struct Callbacks(Arc<Mutex<Vec<Event>>>);

impl std::fmt::Debug for Callbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RDP text clipboard")
    }
}

impl Callbacks {
    fn push(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

impl_as_any!(Callbacks);

impl CliprdrBackend for Callbacks {
    fn temporary_directory(&self) -> &str {
        ""
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }
    fn on_ready(&mut self) {}
    fn on_request_format_list(&mut self) {
        self.push(Event::InitialFormats);
    }
    fn on_format_list_response(&mut self, ok: bool) {
        self.push(Event::Accepted(ok));
    }
    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        self.push(Event::RemoteFormats(
            formats.iter().any(|format| format.id() == TEXT),
        ));
    }
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.push(Event::Request(request.format));
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let text = if !response.is_error() && response.data().len() <= MAX_TEXT * 2 + 2 {
            response
                .to_unicode_string()
                .ok()
                .filter(|text| text.len() <= MAX_TEXT)
                .map(|text| text.replace("\r\n", "\n"))
        } else {
            None
        };
        self.push(Event::Response(text));
    }
    fn on_file_contents_request(&mut self, _: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
}
