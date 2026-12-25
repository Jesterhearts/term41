use std::thread;
use std::time::Duration;
use std::time::Instant;

use x11rb::CURRENT_TIME;
use x11rb::NONE;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::SelectionOwner;

const TEXT: &[u8] = b"Save this text with the binary data.";
const BINARY_MIME: &str = "application/term41-test";
const BINARY: &[u8] = &[0, 10, 255];

x11rb::atom_manager! {
    RequestAtoms: RequestAtomsCookie {
        ATOM_PAIR,
        CLIPBOARD,
        CLIPBOARD_MANAGER,
        MULTIPLE,
        SAVE_TARGETS,
        TARGETS,
        TIMESTAMP,
        UTF8_STRING,
        BINARY_MIME_ATOM: BINARY_MIME.as_bytes(),
        UNSUPPORTED: b"application/term41-unsupported",
        PAIRS: b"TERM41_TEST_PAIRS",
        TEXT_DATA: b"TERM41_TEST_TEXT",
        BINARY_DATA: b"TERM41_TEST_BINARY",
        FAILED_DATA: b"TERM41_TEST_FAILED",
    }
}

struct Requestor {
    connection: RustConnection,
    window: Window,
    atoms: RequestAtoms,
}

impl Requestor {
    fn new() -> Self {
        assert!(std::env::var_os("TERM41_TEST_X11").is_some());
        let (connection, screen) = x11rb::connect(None).unwrap();
        let window = connection.generate_id().unwrap();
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
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        let atoms = RequestAtoms::new(&connection).unwrap().reply().unwrap();
        Self {
            connection,
            window,
            atoms,
        }
    }

    fn clipboard_owner(&self) -> Window {
        self.connection
            .get_selection_owner(self.atoms.CLIPBOARD)
            .unwrap()
            .reply()
            .unwrap()
            .owner
    }
}

fn publish_mixed() -> SelectionOwner {
    let (connection, screen) = x11rb::connect(None).unwrap();
    let parts = vec![("UTF8_STRING", TEXT.into()), (BINARY_MIME, BINARY.into())];
    SelectionOwner::publish(connection, screen, parts).unwrap()
}

fn next_event(requestor: &Requestor) -> Event {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(event) = requestor.connection.poll_for_event().unwrap() {
            return event;
        }
        assert!(Instant::now() < deadline, "no X11 clipboard event arrived");
        thread::sleep(Duration::from_millis(1));
    }
}

fn converted_property(
    requestor: &Requestor,
    target: Atom,
) -> Atom {
    let Event::SelectionNotify(reply) = next_event(requestor) else {
        panic!("expected SelectionNotify for target {target}");
    };
    assert_eq!(
        (reply.requestor, reply.selection, reply.target),
        (requestor.window, requestor.atoms.CLIPBOARD, target),
    );
    reply.property
}

fn convert(
    requestor: &Requestor,
    target: Atom,
    property: Atom,
    time: Timestamp,
) -> Atom {
    requestor
        .connection
        .convert_selection(
            requestor.window,
            requestor.atoms.CLIPBOARD,
            target,
            property,
            time,
        )
        .unwrap()
        .check()
        .unwrap();
    converted_property(requestor, target)
}

fn read_property(
    requestor: &Requestor,
    property: Atom,
    type_: Atom,
    format: u8,
) -> GetPropertyReply {
    let reply = requestor
        .connection
        .get_property(true, requestor.window, property, type_, 0, 64)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        (reply.type_, reply.format, reply.bytes_after),
        (type_, format, 0)
    );
    reply
}

fn read_timestamp(requestor: &Requestor) -> Timestamp {
    let reply = read_property(
        requestor,
        requestor.atoms.TIMESTAMP,
        AtomEnum::INTEGER.into(),
        32,
    );
    assert_eq!(reply.value_len, 1);
    let timestamp = reply.value32().unwrap().next().unwrap();
    assert_ne!(timestamp, CURRENT_TIME);
    timestamp
}

fn write_pairs(
    requestor: &Requestor,
    pairs: &[Atom],
) {
    let atoms = requestor.atoms;
    requestor
        .connection
        .change_property32(
            PropMode::REPLACE,
            requestor.window,
            atoms.PAIRS,
            atoms.ATOM_PAIR,
            pairs,
        )
        .unwrap()
        .check()
        .unwrap();
}

fn assert_multiple(
    requestor: &Requestor,
    time: Timestamp,
) -> Timestamp {
    let atoms = requestor.atoms;
    let first = [[atoms.UTF8_STRING, atoms.TEXT_DATA]];
    let later = [
        [atoms.BINARY_MIME_ATOM, atoms.BINARY_DATA],
        [atoms.TARGETS, atoms.TARGETS],
        [atoms.TIMESTAMP, atoms.TIMESTAMP],
    ];
    let failed = [
        [atoms.UNSUPPORTED, atoms.FAILED_DATA],
        [atoms.MULTIPLE, atoms.FAILED_DATA],
        [atoms.UTF8_STRING, NONE],
    ];
    let pairs: Vec<_> = first
        .into_iter()
        .chain(failed)
        .chain(later)
        .flatten()
        .collect();
    write_pairs(requestor, &pairs);
    assert_eq!(
        convert(requestor, atoms.MULTIPLE, atoms.PAIRS, time),
        atoms.PAIRS
    );

    let reply = read_property(requestor, atoms.PAIRS, atoms.ATOM_PAIR, 32);
    let expected: Vec<_> = first
        .into_iter()
        .chain(failed.map(|[_, destination]| [NONE, destination]))
        .chain(later)
        .flatten()
        .collect();
    assert_eq!(reply.value32().unwrap().collect::<Vec<_>>(), expected);
    assert_eq!(
        read_property(requestor, atoms.TEXT_DATA, atoms.UTF8_STRING, 8).value,
        TEXT
    );
    assert_eq!(
        read_property(requestor, atoms.BINARY_DATA, atoms.BINARY_MIME_ATOM, 8).value,
        BINARY
    );
    let targets = read_property(requestor, atoms.TARGETS, AtomEnum::ATOM.into(), 32);
    let targets: Vec<_> = targets.value32().unwrap().collect();
    for target in [
        atoms.MULTIPLE,
        atoms.TIMESTAMP,
        atoms.UTF8_STRING,
        atoms.BINARY_MIME_ATOM,
    ] {
        assert!(
            targets.contains(&target),
            "target {target} missing from {targets:?}"
        );
    }
    read_timestamp(requestor)
}

#[test]
#[ignore = "requires an isolated Xvfb display with TERM41_TEST_X11 set"]
fn multiple_x11_converts_mixed_data_before_and_during_handoff() {
    let requestor = Requestor::new();
    let atoms = requestor.atoms;
    requestor
        .connection
        .set_selection_owner(requestor.window, atoms.CLIPBOARD_MANAGER, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    let owner = publish_mixed();
    let window = requestor.clipboard_owner();
    let owned_since = assert_multiple(&requestor, CURRENT_TIME);
    assert_eq!(
        convert(&requestor, atoms.MULTIPLE, NONE, CURRENT_TIME),
        NONE
    );
    write_pairs(
        &requestor,
        &[atoms.UTF8_STRING, atoms.TEXT_DATA, atoms.BINARY_MIME_ATOM],
    );
    assert_eq!(
        convert(&requestor, atoms.MULTIPLE, atoms.PAIRS, CURRENT_TIME),
        NONE
    );
    read_property(&requestor, atoms.PAIRS, atoms.ATOM_PAIR, 32);

    let shutdown = thread::spawn(move || owner.shutdown());
    let Event::SelectionRequest(save) = next_event(&requestor) else {
        panic!("expected SAVE_TARGETS handoff request");
    };
    assert_eq!(
        (save.selection, save.target, save.requestor),
        (atoms.CLIPBOARD_MANAGER, atoms.SAVE_TARGETS, window),
    );
    assert_eq!(assert_multiple(&requestor, save.time), owned_since);
    requestor
        .connection
        .send_event(
            false,
            save.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: save.time,
                requestor: save.requestor,
                selection: save.selection,
                target: save.target,
                property: save.property,
            },
        )
        .unwrap()
        .check()
        .unwrap();
    shutdown.join().unwrap().unwrap();
    assert_eq!(requestor.clipboard_owner(), NONE);
}

#[test]
#[ignore = "requires an isolated Xvfb display with TERM41_TEST_X11 set"]
fn x11_timestamp_is_advertised_and_stale_requests_are_rejected() {
    let requestor = Requestor::new();
    let atoms = requestor.atoms;
    let _owner = publish_mixed();

    assert_eq!(
        convert(&requestor, atoms.TARGETS, atoms.TARGETS, CURRENT_TIME),
        atoms.TARGETS
    );
    let targets = read_property(&requestor, atoms.TARGETS, AtomEnum::ATOM.into(), 32);
    assert!(
        targets
            .value32()
            .unwrap()
            .any(|target| target == atoms.TIMESTAMP)
    );
    assert_eq!(
        convert(&requestor, atoms.TIMESTAMP, atoms.TIMESTAMP, CURRENT_TIME),
        atoms.TIMESTAMP,
    );
    let owned_since = read_timestamp(&requestor);

    // Send directly to the owner so a server-side timestamp check cannot
    // satisfy the test.
    let owner = requestor.clipboard_owner();
    requestor
        .connection
        .send_event(
            false,
            owner,
            EventMask::NO_EVENT,
            SelectionRequestEvent {
                response_type: SELECTION_REQUEST_EVENT,
                sequence: 0,
                time: owned_since.wrapping_sub(1),
                owner,
                requestor: requestor.window,
                selection: atoms.CLIPBOARD,
                target: atoms.UTF8_STRING,
                property: atoms.TEXT_DATA,
            },
        )
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(converted_property(&requestor, atoms.UTF8_STRING), NONE);
    for time in [owned_since, CURRENT_TIME] {
        assert_eq!(
            convert(&requestor, atoms.UTF8_STRING, atoms.TEXT_DATA, time),
            atoms.TEXT_DATA
        );
        assert_eq!(
            read_property(&requestor, atoms.TEXT_DATA, atoms.UTF8_STRING, 8).value,
            TEXT,
        );
    }
}
