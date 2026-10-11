//! A client for greetd's IPC protocol (greetd-ipc(7)): log a user in and
//! have greetd start their session once the greeter exits.
//!
//! Each message is a JSON object preceded by its length as a 32-bit
//! integer in native byte order, over the Unix socket in `$GREETD_SOCK`.

use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
};

use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Response {
    Success,
    Error { error_type: String, description: String },
    AuthMessage { auth_message_type: String, auth_message: String },
}

#[derive(Debug)]
pub enum LoginError {
    /// Wrong password (or the account may not log in).
    Denied,
    /// Anything else, in words for the user.
    Failed(String),
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied => f.write_str("Incorrect password"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

struct Connection(UnixStream);

impl Connection {
    fn open() -> Result<Self, LoginError> {
        let path = std::env::var_os("GREETD_SOCK")
            .ok_or_else(|| LoginError::Failed("Not started by greetd".into()))?;
        UnixStream::connect(path)
            .map(Self)
            .map_err(|err| LoginError::Failed(format!("Cannot reach greetd: {err}")))
    }

    fn request(&mut self, request: Value) -> Result<Response, LoginError> {
        let io = |err: std::io::Error| LoginError::Failed(format!("Lost greetd: {err}"));
        let body = request.to_string();
        let len = u32::try_from(body.len()).map_err(|_| LoginError::Failed("Request too long".into()))?;
        self.0.write_all(&len.to_ne_bytes()).map_err(io)?;
        self.0.write_all(body.as_bytes()).map_err(io)?;

        let mut len = [0u8; 4];
        self.0.read_exact(&mut len).map_err(io)?;
        let mut body = vec![0u8; u32::from_ne_bytes(len) as usize];
        self.0.read_exact(&mut body).map_err(io)?;
        serde_json::from_slice(&body).map_err(|err| LoginError::Failed(format!("Unexpected reply: {err}")))
    }

    fn cancel(&mut self) {
        let _ = self.request(json!({ "type": "cancel_session" }));
    }
}

/// Check `password` for `username` and, if it is right, ask greetd to start
/// `command` as their session. The session starts when the greeter exits.
pub fn login(username: &str, password: &str, command: &[String], env: &[String]) -> Result<(), LoginError> {
    let mut greetd = Connection::open()?;
    let mut reply = greetd.request(json!({ "type": "create_session", "username": username }))?;
    let mut password = Some(password);
    loop {
        match reply {
            Response::Success => break,
            Response::Error { error_type, description } => {
                greetd.cancel();
                return Err(if error_type == "auth_error" {
                    LoginError::Denied
                } else {
                    LoginError::Failed(description)
                });
            }
            Response::AuthMessage { auth_message_type, auth_message } => {
                let response = match auth_message_type.as_str() {
                    // The password prompt. A second one (a new password
                    // required, a one-time code) is beyond this greeter.
                    "secret" | "visible" => match password.take() {
                        Some(password) => Value::from(password),
                        None => {
                            greetd.cancel();
                            return Err(LoginError::Failed(auth_message.trim().to_owned()));
                        }
                    },
                    // Information and errors from PAM need no answer.
                    _ => Value::Null,
                };
                reply =
                    greetd.request(json!({ "type": "post_auth_message_response", "response": response }))?;
            }
        }
    }

    match greetd.request(json!({ "type": "start_session", "cmd": command, "env": env }))? {
        Response::Success => Ok(()),
        Response::Error { description, .. } => {
            greetd.cancel();
            Err(LoginError::Failed(description))
        }
        Response::AuthMessage { .. } => {
            greetd.cancel();
            Err(LoginError::Failed("Unexpected reply from greetd".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_replies() {
        let reply: Response = serde_json::from_str(
            r#"{"type":"auth_message","auth_message_type":"secret","auth_message":"Password: "}"#,
        )
        .unwrap();
        assert!(
            matches!(reply, Response::AuthMessage { auth_message_type, .. } if auth_message_type == "secret")
        );
        let reply: Response =
            serde_json::from_str(r#"{"type":"error","error_type":"auth_error","description":"pam"}"#)
                .unwrap();
        assert!(matches!(reply, Response::Error { error_type, .. } if error_type == "auth_error"));
        assert!(matches!(serde_json::from_str(r#"{"type":"success"}"#).unwrap(), Response::Success));
    }
}
