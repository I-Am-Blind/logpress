//! The two servers that accept OTLP, and the terms they accept it on.
//!
//! - [`http`] serves OTLP/HTTP, [`grpc`] serves OTLP/gRPC. They are separate
//!   servers on separate ports because the two protocols share nothing but the
//!   payload.
//! - [`admit`] is what they agree on: how long to wait for the queue and for
//!   durability, and the refusals a client can be told about.
//!
//! Decoding the payload is not here. `logpress_otlp` turns an OTLP request
//! into stored events and back, and knows nothing about sockets, queues or
//! the writer, which is what lets it be tested without any of them.

pub mod admit;
pub mod grpc;
pub mod http;
