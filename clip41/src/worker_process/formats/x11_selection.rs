//! Serve mixed-format X11 selections and release them before worker shutdown.

use std::error::Error;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::ClipboardError;

#[cfg(test)]
mod tests;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        ATOM_PAIR,
        CLIPBOARD,
        CLIPBOARD_MANAGER,
        INTEGER,
        MULTIPLE,
        SAVE_TARGETS,
        TARGETS,
        TERM41_CLIPBOARD_SAVE,
        TIMESTAMP,
    }
}

// Match arboard's handoff budget so an unresponsive manager cannot hold up
// exit.
const HANDOFF_TIMEOUT: Duration = Duration::from_millis(100);

pub(super) struct SelectionOwner {
    connection: Arc<RustConnection>,
    window: Window,
    atoms: Atoms,
    saved: mpsc::Receiver<()>,
    server: Option<thread::JoinHandle<()>>,
}

type X11Result<T> = Result<T, Box<dyn Error>>;
type Targets = Vec<(Atom, Arc<[u8]>)>;

struct Selection {
    atoms: Atoms,
    targets: Targets,
    owned_since: Timestamp,
}

impl SelectionOwner {
    pub(super) fn publish(
        connection: RustConnection,
        screen: usize,
        parts: Vec<(&str, Arc<[u8]>)>,
    ) -> Result<Self, ClipboardError> {
        start_selection(connection, screen, parts)
            .map_err(ClipboardError::backend)?
            .ok_or(ClipboardError::Occupied)
    }

    pub(super) fn shutdown(mut self) -> Result<(), ClipboardError> {
        if let Err(error) = self.handoff() {
            log::debug!("X11 clipboard handoff failed: {error}");
        }
        self.release().map_err(ClipboardError::backend)
    }

    fn handoff(&self) -> X11Result<()> {
        if selection_owner(&self.connection, self.atoms.CLIPBOARD)? != self.window
            || selection_owner(&self.connection, self.atoms.CLIPBOARD_MANAGER)? == x11rb::NONE
        {
            return Ok(());
        }
        self.connection
            .convert_selection(
                self.window,
                self.atoms.CLIPBOARD_MANAGER,
                self.atoms.SAVE_TARGETS,
                self.atoms.TERM41_CLIPBOARD_SAVE,
                x11rb::CURRENT_TIME,
            )?
            .check()?;
        self.saved.recv_timeout(HANDOFF_TIMEOUT)?;
        Ok(())
    }

    fn release(&mut self) -> X11Result<()> {
        let Some(server) = self.server.take() else {
            return Ok(());
        };
        // Destroying our window releases only our selection, even if another
        // client took ownership during the handoff. Check before sending OK.
        self.connection.destroy_window(self.window)?.check()?;
        server.join().map_err(|_| "X11 selection thread panicked")?;
        Ok(())
    }
}

impl Drop for SelectionOwner {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            log::debug!("Could not release X11 clipboard selection: {error}");
        }
    }
}

fn start_selection(
    connection: RustConnection,
    screen: usize,
    parts: Vec<(&str, Arc<[u8]>)>,
) -> X11Result<Option<SelectionOwner>> {
    let atoms = Atoms::new(&connection)?.reply()?;
    let targets = intern_targets(&connection, parts)?;
    let window = create_window(&connection, screen)?;
    let owned_since = prepare_handoff(&connection, window, atoms.TERM41_CLIPBOARD_SAVE, &targets)?;
    let selection = Selection {
        atoms,
        targets,
        owned_since,
    };
    let connection = Arc::new(connection);
    let server_connection = connection.clone();
    let (notify, saved) = mpsc::sync_channel(1);
    let server = thread::Builder::new()
        .name("clipboard-x11-selection".into())
        .spawn(move || serve_selection(&server_connection, window, selection, notify))?;
    let owner = SelectionOwner {
        connection,
        window,
        atoms,
        saved,
        server: Some(server),
    };
    owner
        .connection
        .set_selection_owner(window, atoms.CLIPBOARD, owned_since)?
        .check()?;
    if selection_owner(&owner.connection, atoms.CLIPBOARD)? != window {
        return Ok(None);
    }
    Ok(Some(owner))
}

fn selection_owner(
    connection: &RustConnection,
    selection: Atom,
) -> X11Result<Window> {
    Ok(connection.get_selection_owner(selection)?.reply()?.owner)
}

fn create_window(
    connection: &RustConnection,
    screen: usize,
) -> X11Result<Window> {
    let window = connection.generate_id()?;
    connection
        .create_window(
            0,
            window,
            connection.setup().roots[screen].root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
    Ok(window)
}

fn intern_targets(
    connection: &RustConnection,
    parts: Vec<(&str, Arc<[u8]>)>,
) -> X11Result<Targets> {
    parts
        .into_iter()
        .map(|(name, bytes)| {
            let atom = connection
                .intern_atom(false, name.as_bytes())?
                .reply()?
                .atom;
            Ok((atom, bytes))
        })
        .collect()
}

fn prepare_handoff(
    connection: &RustConnection,
    window: Window,
    property: Atom,
    targets: &Targets,
) -> X11Result<Timestamp> {
    let to_save: Vec<_> = targets.iter().map(|(atom, _)| *atom).collect();
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            property,
            AtomEnum::ATOM,
            &to_save,
        )?
        .check()?;
    // The server timestamps the property change, so we can use it to take
    // ownership.
    loop {
        match connection.wait_for_event()? {
            Event::PropertyNotify(event)
                if event.response_type == PROPERTY_NOTIFY_EVENT
                    && event.window == window
                    && event.atom == property
                    && event.state == Property::NEW_VALUE =>
            {
                if event.time != x11rb::CURRENT_TIME {
                    return Ok(event.time);
                }
                connection
                    .change_property32(PropMode::APPEND, window, property, AtomEnum::ATOM, &[])?
                    .check()?;
            }
            Event::DestroyNotify(event) if event.window == window => {
                return Err("X11 selection window was destroyed before ownership".into());
            }
            _ => {}
        }
    }
}

fn time_precedes(
    time: Timestamp,
    reference: Timestamp,
) -> bool {
    // X11 timestamps wrap at 32 bits. Compare their signed difference.
    (time.wrapping_sub(reference) as i32) < 0
}

fn serve_selection(
    connection: &RustConnection,
    window: Window,
    selection: Selection,
    saved: mpsc::SyncSender<()>,
) {
    let Selection {
        atoms, owned_since, ..
    } = selection;
    let mut selection = Some(selection);
    while let Ok(event) = connection.wait_for_event() {
        match event {
            Event::DestroyNotify(event) if event.window == window => return,
            Event::SelectionClear(event)
                if event.selection == atoms.CLIPBOARD
                    && event.owner == window
                    && !time_precedes(event.time, owned_since) =>
            {
                selection = None;
            }
            Event::SelectionNotify(event)
                if (
                    event.requestor,
                    event.selection,
                    event.target,
                    event.property,
                ) == (
                    window,
                    atoms.CLIPBOARD_MANAGER,
                    atoms.SAVE_TARGETS,
                    atoms.TERM41_CLIPBOARD_SAVE,
                ) =>
            {
                let _ = saved.try_send(());
            }
            Event::SelectionRequest(event) if event.selection == atoms.CLIPBOARD => {
                if let Err(error) = answer_request(connection, selection.as_ref(), event) {
                    log::debug!("Could not answer X11 clipboard request: {error}");
                }
            }
            _ => {}
        }
    }
}

fn answer_request(
    connection: &RustConnection,
    selection: Option<&Selection>,
    request: SelectionRequestEvent,
) -> X11Result<()> {
    let Some(selection) = selection.filter(|selection| {
        request.time == x11rb::CURRENT_TIME || !time_precedes(request.time, selection.owned_since)
    }) else {
        return notify_requestor(connection, request, x11rb::NONE);
    };
    let multiple = request.target == selection.atoms.MULTIPLE;
    let property = if !multiple && request.property == x11rb::NONE {
        request.target
    } else {
        request.property
    };
    let written = if multiple {
        convert_multiple(connection, selection, request.requestor, property)
    } else {
        convert_target(
            connection,
            selection,
            request.requestor,
            request.target,
            property,
        )
    };
    let property = match written {
        Ok(true) => property,
        Ok(false) => x11rb::NONE,
        Err(error) => {
            log::debug!("X11 clipboard conversion failed: {error}");
            x11rb::NONE
        }
    };
    notify_requestor(connection, request, property)
}

fn convert_multiple(
    connection: &RustConnection,
    selection: &Selection,
    requestor: Window,
    property: Atom,
) -> X11Result<bool> {
    if property == x11rb::NONE {
        return Ok(false);
    }
    let atoms = selection.atoms;
    let reply = connection
        .get_property(false, requestor, property, atoms.ATOM_PAIR, 0, u32::MAX)?
        .reply()?;
    if reply.type_ != atoms.ATOM_PAIR || reply.bytes_after != 0 {
        return Ok(false);
    }
    let Some(values) = reply.value32() else {
        return Ok(false);
    };
    let mut values: Vec<_> = values.collect();
    let (pairs, remainder) = values.as_chunks_mut::<2>();
    if !remainder.is_empty() {
        return Ok(false);
    }
    let mut failed = false;
    for [target, destination] in pairs {
        if *destination == x11rb::NONE
            || *target == atoms.MULTIPLE
            || !convert_target(connection, selection, requestor, *target, *destination)
                .is_ok_and(|written| written)
        {
            *target = x11rb::NONE;
            failed = true;
        }
    }
    if failed {
        connection
            .change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                atoms.ATOM_PAIR,
                &values,
            )?
            .check()?;
    }
    Ok(true)
}

fn convert_target(
    connection: &RustConnection,
    selection: &Selection,
    requestor: Window,
    target: Atom,
    property: Atom,
) -> X11Result<bool> {
    let atoms = selection.atoms;
    let written = if target == atoms.TARGETS {
        let offered: Vec<_> = [
            atoms.TARGETS,
            atoms.SAVE_TARGETS,
            atoms.MULTIPLE,
            atoms.TIMESTAMP,
        ]
        .into_iter()
        .chain(selection.targets.iter().map(|(atom, _)| *atom))
        .collect();
        connection.change_property32(
            PropMode::REPLACE,
            requestor,
            property,
            AtomEnum::ATOM,
            &offered,
        )
    } else if target == atoms.TIMESTAMP {
        connection.change_property32(
            PropMode::REPLACE,
            requestor,
            property,
            atoms.INTEGER,
            &[selection.owned_since],
        )
    } else if let Some((_, bytes)) = selection.targets.iter().find(|(atom, _)| *atom == target) {
        connection.change_property8(PropMode::REPLACE, requestor, property, target, bytes)
    } else {
        return Ok(false);
    };
    written?.check()?;
    Ok(true)
}

fn notify_requestor(
    connection: &RustConnection,
    request: SelectionRequestEvent,
    property: Atom,
) -> X11Result<()> {
    connection
        .send_event(
            false,
            request.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: request.time,
                requestor: request.requestor,
                selection: request.selection,
                target: request.target,
                property,
            },
        )?
        .check()?;
    Ok(())
}
