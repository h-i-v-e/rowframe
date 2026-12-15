use super::receive::{
    Frame, PostgresTransactionStatus, read_parameter_status, read_ready, read_server_error,
};
use super::{PostgresCredentials, PostgresError};
use crate::Error;

#[cfg(feature = "postgres-tcp")]
use postgres_protocol::authentication::{
    md5_hash,
    sasl::{ChannelBinding, SCRAM_SHA_256, SCRAM_SHA_256_PLUS, ScramSha256},
};

const UNEXPECTED_FRAME: Error = Error::Protocol("unexpected PostgreSQL startup frame");
const UNSUPPORTED_AUTH: Error =
    Error::Unsupported("PostgreSQL server requested an unsupported authentication method");

pub(super) enum StartupAction<'a> {
    Continue,
    Ready(PostgresTransactionStatus),
    Password {
        bytes: &'a [u8],
        nul_terminate: bool,
    },
    #[cfg_attr(not(feature = "postgres-tcp"), allow(dead_code))]
    SaslInitial {
        mechanism: &'static str,
        data: &'a [u8],
    },
}

enum State {
    Initial,
    AwaitingOk,
    Authenticated,
    #[cfg(feature = "postgres-tcp")]
    Md5(String),
    #[cfg(feature = "postgres-tcp")]
    ScramInitial {
        mechanism: &'static str,
        scram: ScramSha256,
    },
    #[cfg(feature = "postgres-tcp")]
    ScramContinued(ScramSha256),
    #[cfg(feature = "postgres-tcp")]
    Failed,
}

impl State {
    fn action(&self) -> StartupAction<'_> {
        match self {
            #[cfg(feature = "postgres-tcp")]
            Self::Md5(response) => StartupAction::Password {
                bytes: response.as_bytes(),
                nul_terminate: true,
            },
            #[cfg(feature = "postgres-tcp")]
            Self::ScramInitial { mechanism, scram } => StartupAction::SaslInitial {
                mechanism,
                data: scram.message(),
            },
            #[cfg(feature = "postgres-tcp")]
            Self::ScramContinued(scram) => StartupAction::Password {
                bytes: scram.message(),
                nul_terminate: false,
            },
            _ => StartupAction::Continue,
        }
    }
}

pub(super) struct Startup<'a> {
    credentials: PostgresCredentials<'a>,
    secure: bool,
    #[cfg(feature = "postgres-tcp")]
    channel_binding: Option<Vec<u8>>,
    state: State,
}

impl<'a> Startup<'a> {
    pub(super) fn new(
        credentials: PostgresCredentials<'a>,
        secure: bool,
        channel_binding: Option<Vec<u8>>,
    ) -> Self {
        #[cfg(not(feature = "postgres-tcp"))]
        let _ = channel_binding;
        Self {
            credentials,
            secure,
            #[cfg(feature = "postgres-tcp")]
            channel_binding: channel_binding.filter(|binding| secure && !binding.is_empty()),
            state: State::Initial,
        }
    }

    pub(super) fn accept(&mut self, frame: Frame<'_>) -> Result<StartupAction<'_>, Error> {
        let authenticated = matches!(self.state, State::Authenticated);
        match frame.tag {
            b'R' if !authenticated => self.authenticate(frame.body),
            b'S' if authenticated => {
                read_parameter_status(frame.body)?;
                Ok(StartupAction::Continue)
            }
            b'K' if authenticated && frame.body.len() == 8 => Ok(StartupAction::Continue),
            b'N' => Ok(StartupAction::Continue),
            b'E' => Err(read_server_error(frame.body)?),
            b'Z' if authenticated => Ok(StartupAction::Ready(read_ready(frame.body)?)),
            _ => Err(UNEXPECTED_FRAME),
        }
    }

    #[cfg(feature = "postgres-async")]
    pub(super) async fn accept_async(
        &mut self,
        frame: Frame<'_>,
    ) -> Result<StartupAction<'_>, Error> {
        if let (State::ScramInitial { .. }, b'R', [0, 0, 0, 11, challenge @ ..]) =
            (&self.state, frame.tag, frame.body)
        {
            let scram = self.take_scram_initial()?;
            // The worker owns this frame's challenge because it can outlive the caller's buffer.
            let challenge = challenge.to_vec();
            let scram = tokio::task::spawn_blocking(move || update_scram(scram, &challenge))
                .await
                .map_err(|_| PostgresError::Authentication("PostgreSQL SCRAM worker failed"))??;
            self.state = State::ScramContinued(scram);
            return Ok(self.state.action());
        }
        self.accept(frame)
    }

    fn authenticate(&mut self, body: &[u8]) -> Result<StartupAction<'_>, Error> {
        match (&mut self.state, body) {
            (State::Initial | State::AwaitingOk, [0, 0, 0, 0]) => {
                self.state = State::Authenticated;
            }
            (State::Initial, [0, 0, 0, 3]) => return self.cleartext_password(),
            #[cfg(feature = "postgres-tcp")]
            (State::Md5(_), [0, 0, 0, 0]) => self.state = State::Authenticated,
            #[cfg(feature = "postgres-tcp")]
            (State::Initial, [0, 0, 0, 5, a, b, c, d]) => {
                let response = md5_hash(
                    self.credentials.user.as_bytes(),
                    self.password()?,
                    [*a, *b, *c, *d],
                );
                self.state = State::Md5(response);
            }
            #[cfg(feature = "postgres-tcp")]
            (State::Initial, [0, 0, 0, 10, mechanisms @ ..]) => {
                let password = self.password()?;
                let (mechanism, binding) = choose_scram(mechanisms, self.channel_binding.take())?;
                self.state = State::ScramInitial {
                    mechanism,
                    scram: ScramSha256::new(password, binding),
                };
            }
            #[cfg(feature = "postgres-tcp")]
            (State::ScramInitial { .. }, [0, 0, 0, 11, challenge @ ..]) => {
                let scram = update_scram(self.take_scram_initial()?, challenge)?;
                self.state = State::ScramContinued(scram);
            }
            #[cfg(feature = "postgres-tcp")]
            (State::ScramContinued(scram), [0, 0, 0, 12, proof @ ..]) => {
                scram.finish(proof).map_err(|_| {
                    PostgresError::Authentication(
                        "PostgreSQL SCRAM server proof verification failed",
                    )
                })?;
                self.state = State::AwaitingOk;
            }
            (State::Initial, [a, b, c, d, ..]) if [*a, *b, *c, *d] != [0; 4] => {
                return Err(UNSUPPORTED_AUTH);
            }
            _ => return Err(UNEXPECTED_FRAME),
        }
        Ok(self.state.action())
    }

    fn password(&self) -> Result<&'a [u8], Error> {
        self.credentials
            .password
            .ok_or(Error::Postgres(PostgresError::Authentication(
                "PostgreSQL server requested a password",
            )))
    }

    fn cleartext_password(&mut self) -> Result<StartupAction<'_>, Error> {
        if !self.secure {
            return Err(Error::Postgres(PostgresError::Authentication(
                "PostgreSQL cleartext password authentication requires TLS",
            )));
        }
        let bytes = self.password()?;
        if bytes.contains(&0) {
            return Err(Error::InvalidInput("PostgreSQL password contains a NUL"));
        }
        self.state = State::AwaitingOk;
        Ok(StartupAction::Password {
            bytes,
            nul_terminate: true,
        })
    }

    #[cfg(feature = "postgres-tcp")]
    fn take_scram_initial(&mut self) -> Result<ScramSha256, Error> {
        match std::mem::replace(&mut self.state, State::Failed) {
            State::ScramInitial { scram, .. } => Ok(scram),
            _ => Err(UNEXPECTED_FRAME),
        }
    }
}

#[cfg(feature = "postgres-tcp")]
fn choose_scram(
    data: &[u8],
    channel_binding: Option<Vec<u8>>,
) -> Result<(&'static str, ChannelBinding), Error> {
    const MALFORMED: Error = Error::Protocol("invalid PostgreSQL SASL mechanism list");
    let list = data.strip_suffix(b"\0\0").ok_or(MALFORMED)?;
    let mut scram = false;
    let mut plus = false;
    for mechanism in list.split(|&byte| byte == 0) {
        match mechanism {
            [] => return Err(MALFORMED),
            b"SCRAM-SHA-256" => scram = true,
            b"SCRAM-SHA-256-PLUS" => plus = true,
            _ => {}
        }
    }

    match (scram, plus, channel_binding) {
        (_, true, Some(binding)) => Ok((
            SCRAM_SHA_256_PLUS,
            ChannelBinding::tls_server_end_point(binding),
        )),
        (true, _, Some(_)) => Ok((SCRAM_SHA_256, ChannelBinding::unrequested())),
        (true, _, None) => Ok((SCRAM_SHA_256, ChannelBinding::unsupported())),
        _ => Err(Error::Unsupported(
            "PostgreSQL server offered no compatible SASL mechanism",
        )),
    }
}

#[cfg(feature = "postgres-tcp")]
fn update_scram(mut scram: ScramSha256, challenge: &[u8]) -> Result<ScramSha256, Error> {
    scram
        .update(challenge)
        .map_err(|_| PostgresError::Authentication("invalid PostgreSQL SCRAM challenge"))?;
    Ok(scram)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREDENTIALS: PostgresCredentials<'_> = PostgresCredentials {
        user: "md5_user",
        database: "example",
        password: Some(b"password"),
    };

    fn auth_frame(body: &[u8]) -> Frame<'_> {
        Frame {
            start: 0,
            tag: b'R',
            body,
        }
    }

    #[test]
    fn cleartext_password_requires_tls_and_is_sent_once() {
        let request = b"\0\0\0\x03";
        let mut plain = Startup::new(CREDENTIALS, false, None);
        assert!(matches!(
            plain.accept(auth_frame(request)),
            Err(Error::Postgres(PostgresError::Authentication(_)))
        ));

        let mut secure = Startup::new(CREDENTIALS, true, None);
        assert!(matches!(
            secure.accept(auth_frame(request)),
            Ok(StartupAction::Password {
                bytes: b"password",
                nul_terminate: true
            })
        ));
        assert!(matches!(
            secure.accept(auth_frame(request)),
            Err(Error::Protocol(_))
        ));
    }

    #[cfg(feature = "postgres-tcp")]
    #[test]
    fn md5_password_uses_the_server_salt_and_user() {
        let mut startup = Startup::new(CREDENTIALS, false, None);
        assert!(matches!(
            startup.accept(auth_frame(b"\0\0\0\x05\x2a\x3d\x8f\xe0")),
            Ok(StartupAction::Password {
                bytes: b"md562af4dd09bbb41884907a838a3233294",
                nul_terminate: true
            })
        ));
        assert!(matches!(
            startup.accept(auth_frame(b"\0\0\0\0")),
            Ok(StartupAction::Continue)
        ));
    }

    #[cfg(feature = "postgres-tcp")]
    #[test]
    fn scram_prefers_plus_and_rejects_an_invalid_server_proof() {
        let mut startup = Startup::new(CREDENTIALS, true, Some(vec![7; 32]));
        let challenge = match startup
            .accept(auth_frame(b"\0\0\0\nSCRAM-SHA-256\0SCRAM-SHA-256-PLUS\0\0"))
            .unwrap()
        {
            StartupAction::SaslInitial { mechanism, data } => {
                assert_eq!(mechanism, SCRAM_SHA_256_PLUS);
                let nonce = std::str::from_utf8(data)
                    .unwrap()
                    .strip_prefix("p=tls-server-end-point,,n=,r=")
                    .unwrap();
                format!("\0\0\0\x0br={nonce}server,s=c2FsdA==,i=4096")
            }
            _ => panic!("expected a SCRAM initial response"),
        };
        assert!(matches!(
            startup.accept(auth_frame(challenge.as_bytes())),
            Ok(StartupAction::Password {
                nul_terminate: false,
                ..
            })
        ));
        assert!(matches!(
            startup.accept(auth_frame(b"\0\0\0\0")),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            startup.accept(auth_frame(
                b"\0\0\0\x0cv=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
            )),
            Err(Error::Postgres(PostgresError::Authentication(_)))
        ));
    }
}
