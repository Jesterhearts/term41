use selftest41::DemoId;
use selftest41::catalog;

pub fn demo_index(id: DemoId) -> usize {
    catalog()
        .iter()
        .position(|demo| demo.id == id)
        .expect("demo missing from the catalog")
}

pub fn advance_to_demo(steps: usize) -> Vec<u8> {
    let mut keys = vec![b'j'; steps];
    keys.push(b'\r');
    keys
}

pub fn open_demo(id: DemoId) -> Vec<u8> {
    [b"\x1b[H".as_slice(), &advance_to_demo(demo_index(id))].concat()
}
