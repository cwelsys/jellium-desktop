use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message")]
pub enum Request {
    Ping,
    /// A second launch asking the running instance to bring its window back.
    Show,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message")]
pub enum Response {
    Pong,
    Shown,
}

/// Answers `req`. `show` runs on the IPC task: signal or post only, never
/// block.
pub fn handle(req: &Request, show: impl Fn()) -> Response {
    match req {
        Request::Ping => Response::Pong,
        Request::Show => {
            show();
            Response::Shown
        }
    }
}
