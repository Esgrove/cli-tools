//! Fuzz the decoding of queue requests from other processes.
//!
//! No input may panic, and a decoded request must survive another round through its encoding.

#![no_main]

use cli_tools_filemove::protocol::{PROTOCOL_VERSION, QueueRequest};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut message = vec![PROTOCOL_VERSION];
    message.extend_from_slice(data);
    let Ok(request) = QueueRequest::decode(&message) else {
        return;
    };
    if let QueueRequest::Submit(job) = &request {
        let _ = job.validate();
    }
    let encoded = request.encode().expect("a decoded request has valid paths");
    let decoded = QueueRequest::decode(&encoded).expect("an encoded request can be read");
    assert_eq!(decoded, request);
});
