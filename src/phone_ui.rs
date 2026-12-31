use alloc::{rc::Rc, vec::Vec};
use core::cell::RefCell;

use slint::{ComponentHandle as _, Weak};

use crate::intercom::{self, Action, CallProgress, Device, Directory, Error, LOCAL_ID};

use crate::intercom_audio;

use super::{IntercomPeer, PlayerScreen};

pub(super) struct PhoneUi {
    phone: Rc<RefCell<Phone>>,
}

struct Phone {
    screen: Weak<PlayerScreen>,
    directory: Option<Directory>,
    network_error: Option<Error>,
    action_error: Option<Error>,
    waiting: Option<&'static str>,
}

impl PhoneUi {
    pub(super) fn new(screen: &PlayerScreen) -> Self {
        let phone = Rc::new(RefCell::new(Phone {
            screen: screen.as_weak(),
            directory: None,
            network_error: None,
            action_error: None,
            waiting: None,
        }));
        let dial = Rc::clone(&phone);
        screen.on_intercom_dial(move |index| {
            if let Ok(index) = usize::try_from(index) {
                dial.borrow_mut().dial(index);
            }
        });
        let hang_up = Rc::clone(&phone);
        screen.on_intercom_hang_up(move || hang_up.borrow_mut().hang_up());
        screen.on_intercom_toggle_mic(intercom_audio::toggle_mic);
        screen.on_intercom_toggle_speaker(intercom_audio::toggle_speaker);
        Self { phone }
    }

    pub(super) fn update(&self, screen: &PlayerScreen) {
        let mic_muted = intercom_audio::mic_muted();
        let speaker_muted = intercom_audio::speaker_muted();
        let synced = intercom_audio::bridge_synced();
        if screen.get_intercom_mic_muted() != mic_muted {
            screen.set_intercom_mic_muted(mic_muted);
        }
        if screen.get_intercom_speaker_muted() != speaker_muted {
            screen.set_intercom_speaker_muted(speaker_muted);
        }
        if screen.get_intercom_audio_synced() != synced {
            screen.set_intercom_audio_synced(synced);
        }
        let directory = intercom::take_directory();
        let action = intercom::take_action_result();
        if directory.is_none() && action.is_none() {
            return;
        }
        let mut phone = self.phone.borrow_mut();
        if let Some(result) = directory {
            match result {
                Ok(directory) => {
                    phone.network_error = None;
                    phone.directory = Some(directory);
                }
                Err(error) => phone.network_error = Some(error),
            }
        }
        if let Some(result) = action {
            phone.waiting = None;
            phone.action_error = result.err();
        }
        phone.render();
    }
}

impl Phone {
    fn dial(&mut self, index: usize) {
        let Some(directory) = &self.directory else {
            return;
        };
        if !self.can_dial(directory) {
            return;
        }
        if let Some(device) = directory
            .devices
            .iter()
            .filter(|device| device.id != LOCAL_ID)
            .nth(index)
            && device.available()
        {
            self.send(Action::Dial(device.id.clone()), "Starting call…");
        }
    }

    fn hang_up(&mut self) {
        if self.network_error.is_some() || self.waiting.is_some() {
            return;
        }
        if let Some(call) = self.directory.as_ref().and_then(Directory::local_call) {
            self.send(Action::HangUp(call.room.clone()), "Ending call…");
        }
    }

    fn send(&mut self, action: Action, waiting: &'static str) {
        self.waiting = Some(waiting);
        self.action_error = None;
        self.render();
        intercom::request(action);
    }

    fn can_dial(&self, directory: &Directory) -> bool {
        self.network_error.is_none()
            && self.waiting.is_none()
            && directory.local_call().is_none()
            && directory.local_device().is_some_and(Device::available)
    }

    fn status(&self, no_peers: bool) -> &'static str {
        if let Some(error) = self.network_error {
            return error.message();
        }
        if let Some(error) = self.action_error {
            return error.message();
        }
        if let Some(waiting) = self.waiting {
            return waiting;
        }
        let Some(directory) = &self.directory else {
            return "Connecting to Intercom…";
        };
        match directory.local_device() {
            None => "This satellite has not checked in",
            Some(local) if !local.online => "This satellite’s bridge is offline",
            Some(local) if !local.available() && directory.local_call().is_none() => {
                "This satellite is busy"
            }
            Some(_) if no_peers => "No other satellites have checked in",
            Some(_) => "",
        }
    }

    fn render(&self) {
        let Some(screen) = self.screen.upgrade() else {
            return;
        };
        let mut peers = Vec::new();
        let mut call = None;
        if let Some(directory) = &self.directory {
            let can_dial = self.can_dial(directory);
            peers.extend(
                directory
                    .devices
                    .iter()
                    .filter(|device| device.id != LOCAL_ID)
                    .map(|device| IntercomPeer {
                        name: device.label().into(),
                        status: if !device.online {
                            "Offline"
                        } else if device.available() {
                            "Available"
                        } else {
                            "Busy"
                        }
                        .into(),
                        can_call: can_dial && device.available(),
                    }),
            );
            call = directory
                .local_call()
                .map(|call| (directory, call, directory.call_progress(call)));
        }
        screen.set_intercom_status(self.status(peers.is_empty()).into());
        screen.set_intercom_peers(peers.as_slice().into());
        screen.set_intercom_in_call(call.is_some());
        screen.set_intercom_can_hang_up(
            call.is_some() && self.network_error.is_none() && self.waiting.is_none(),
        );
        if let Some((directory, call, progress)) = call {
            let other: Vec<_> = call
                .ids
                .iter()
                .filter(|id| *id != LOCAL_ID)
                .map(|id| directory.device_label(id))
                .collect();
            screen.set_intercom_call_name(if other.is_empty() {
                "Intercom operator".into()
            } else {
                other.join(", ").into()
            });
            let status = if self.network_error.is_some() {
                "Call status unavailable"
            } else {
                match progress {
                    CallProgress::Connecting => "Connecting…",
                    CallProgress::Connected => "In call",
                    CallProgress::AudioIssue => "Waiting for satellite audio",
                }
            };
            screen.set_intercom_call_status(status.into());
        }
    }
}
