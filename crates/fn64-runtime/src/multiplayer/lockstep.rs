use super::*;

/// Versioned simulation-state SHA-256 produced at a committed guest boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimulationStateDigest([u8; 32]);

impl SimulationStateDigest {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockstepSessionConfig {
    pub session: NetplaySessionId,
    pub ports: ControllerPortSet,
    pub delay: InputDelay,
    /// Bounds the input mailbox, input reorder window, and unmatched digests.
    pub capacity: NonZeroUsize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockstepPollDigest {
    pub session: NetplaySessionId,
    pub ordinal: ControllerPollOrdinal,
    pub digest: SimulationStateDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesyncReport {
    pub ordinal: ControllerPollOrdinal,
    pub local: SimulationStateDigest,
    pub remote: SimulationStateDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("lockstep simulation diverged at poll {}", .0.ordinal.get())]
pub struct LockstepDesyncError(pub DesyncReport);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum LockstepSessionError {
    #[error(transparent)]
    Config(#[from] BrokerConfigError),
    #[error(
        "input delay {} must be strictly less than reorder capacity {capacity}",
        delay.polls()
    )]
    StartupExceedsCapacity {
        delay: InputDelay,
        capacity: NonZeroUsize,
    },
    #[error("expected {} startup bundles, received {found}", delay.polls())]
    StartupLength { delay: InputDelay, found: usize },
    #[error("expected startup poll {}, received {}", expected.get(), found.get())]
    StartupOrdinal {
        expected: ControllerPollOrdinal,
        found: ControllerPollOrdinal,
    },
    #[error(transparent)]
    StartupBundle(#[from] BrokerSubmitError),
    #[error(transparent)]
    InputBundle(#[from] InputBundleError),
    #[error(transparent)]
    InputMailbox(#[from] InputMailboxError),
    #[error("expected session {expected:?}, received {found:?}")]
    WrongSession {
        expected: NetplaySessionId,
        found: NetplaySessionId,
    },
    #[error("expected port set {expected:?}, received {found:?}")]
    WrongPorts {
        expected: ControllerPortSet,
        found: ControllerPortSet,
    },
    #[error("expected local poll {}, received {}", expected.get(), found.get())]
    LocalDigestOrdinal {
        expected: ControllerPollOrdinal,
        found: ControllerPollOrdinal,
    },
    #[error("digest for poll {} has already been compared", ordinal.get())]
    StaleDigest { ordinal: ControllerPollOrdinal },
    #[error("received a second remote digest for poll {}", ordinal.get())]
    DuplicateDigest { ordinal: ControllerPollOrdinal },
    #[error("digest for poll {} is outside the window starting at {}", ordinal.get(), first.get())]
    DigestOutsideWindow {
        ordinal: ControllerPollOrdinal,
        first: ControllerPollOrdinal,
    },
    #[error("lockstep poll ordinal exhausted")]
    OrdinalExhausted,
    #[error(transparent)]
    Desync(#[from] LockstepDesyncError),
}

/// The coordinator for one peer in a two-peer loopback session. Each peer
/// installs its returned source in its own simulation. The host supplies one
/// externally assembled complete bundle per poll to each peer via
/// [`Self::ingest_bundle`] (never twice for the same ordinal), exchanges poll
/// digests, and drives the two simulation boundaries.
///
/// `start` requires `delay < capacity` so the bundle for `p + delay` can be
/// ingested before poll `p` is consumed; when peers may run skewed up to
/// `delay` polls apart, size `capacity >= 2 * delay + 2`.
pub struct LoopbackLockstepSession {
    config: LockstepSessionConfig,
    ingress: InputIngress,
    digests: LockstepDigestTracker,
}

impl LoopbackLockstepSession {
    /// Accept exactly the caller-supplied contiguous prefix `0..delay`.
    pub fn start(
        config: LockstepSessionConfig,
        startup: &[InputBundle],
    ) -> Result<(Self, BrokeredInputSource), LockstepSessionError> {
        let delay = config.delay.polls();
        if u64::try_from(config.capacity.get()).is_ok_and(|capacity| delay >= capacity) {
            return Err(LockstepSessionError::StartupExceedsCapacity {
                delay: config.delay,
                capacity: config.capacity,
            });
        }
        if u64::try_from(startup.len()) != Ok(delay) {
            return Err(LockstepSessionError::StartupLength {
                delay: config.delay,
                found: startup.len(),
            });
        }

        let first = ControllerPollOrdinal::ZERO;
        let (ingress, mut source) =
            bounded_input_loopback(config.session, config.ports, config.capacity, first)?;
        for (ordinal, &bundle) in (0..delay).map(ControllerPollOrdinal::new).zip(startup) {
            if bundle.poll_ordinal() != ordinal {
                return Err(LockstepSessionError::StartupOrdinal {
                    expected: ordinal,
                    found: bundle.poll_ordinal(),
                });
            }
            source.broker.submit(bundle)?;
        }
        Ok((
            Self {
                config,
                ingress,
                digests: LockstepDigestTracker::new(config),
            },
            source,
        ))
    }

    /// Label a complete sample captured at the opening of `observed` for
    /// delivery at `observed + delay`. The host delivers each poll's single
    /// complete bundle once per peer through [Self::ingest_bundle].
    pub fn capture_local_input(
        &self,
        observed: ControllerPollOrdinal,
        inputs: impl IntoIterator<Item = (ControllerPort, ContInput)>,
    ) -> Result<InputBundle, LockstepSessionError> {
        self.digests.check_desync()?;
        let target = observed
            .checked_after(self.config.delay)
            .filter(|target| target.checked_next().is_some())
            .ok_or(LockstepSessionError::OrdinalExhausted)?;
        let bundle = InputBundle::try_new(self.config.session, target, inputs)?;
        if bundle.ports() != self.config.ports {
            return Err(LockstepSessionError::WrongPorts {
                expected: self.config.ports,
                found: bundle.ports(),
            });
        }
        Ok(bundle)
    }

    /// Deliver an exchanged or externally assembled complete bundle. Exact
    /// ordinal and protocol checks are owned by the simulation-side broker.
    pub fn ingest_bundle(&self, bundle: InputBundle) -> Result<(), LockstepSessionError> {
        self.digests.check_desync()?;
        self.ingress.try_submit(bundle)?;
        Ok(())
    }

    /// Record the digest for the next committed local poll.
    pub fn record_local_digest(
        &mut self,
        ordinal: ControllerPollOrdinal,
        digest: SimulationStateDigest,
    ) -> Result<LockstepPollDigest, LockstepSessionError> {
        self.digests.record_local_digest(ordinal, digest)
    }

    /// Accept a reordered remote report and compare the contiguous prefix.
    pub fn receive_remote_digest(
        &mut self,
        report: LockstepPollDigest,
    ) -> Result<(), LockstepSessionError> {
        self.digests.receive_remote_digest(report)
    }
}

/// Host-owned digest comparison for peers using either mailbox or UDP delivery.
pub struct LockstepDigestTracker {
    config: LockstepSessionConfig,
    next_local_digest: ControllerPollOrdinal,
    next_comparison: ControllerPollOrdinal,
    local: BTreeMap<ControllerPollOrdinal, SimulationStateDigest>,
    remote: BTreeMap<ControllerPollOrdinal, SimulationStateDigest>,
    desync: Option<LockstepDesyncError>,
}

impl LockstepDigestTracker {
    pub fn new(config: LockstepSessionConfig) -> Self {
        Self {
            config,
            next_local_digest: ControllerPollOrdinal::ZERO,
            next_comparison: ControllerPollOrdinal::ZERO,
            local: BTreeMap::new(),
            remote: BTreeMap::new(),
            desync: None,
        }
    }

    /// First poll whose two committed digests have yet to compare equal.
    pub fn next_comparison_ordinal(&self) -> ControllerPollOrdinal {
        self.next_comparison
    }

    /// Record the digest for the next committed local poll and return the
    /// report to exchange with the other peer.
    pub fn record_local_digest(
        &mut self,
        ordinal: ControllerPollOrdinal,
        digest: SimulationStateDigest,
    ) -> Result<LockstepPollDigest, LockstepSessionError> {
        self.check_desync()?;
        if ordinal != self.next_local_digest {
            return Err(LockstepSessionError::LocalDigestOrdinal {
                expected: self.next_local_digest,
                found: ordinal,
            });
        }
        self.check_digest_window(ordinal)?;
        self.next_local_digest = ordinal
            .checked_next()
            .ok_or(LockstepSessionError::OrdinalExhausted)?;
        self.local.insert(ordinal, digest);
        self.compare_ready_digests()?;
        Ok(LockstepPollDigest {
            session: self.config.session,
            ordinal,
            digest,
        })
    }

    /// Accept reordered remote reports. Compare only the contiguous prefix
    /// so the first reported mismatch is the first divergent poll.
    pub fn receive_remote_digest(
        &mut self,
        report: LockstepPollDigest,
    ) -> Result<(), LockstepSessionError> {
        self.check_desync()?;
        let LockstepPollDigest {
            session,
            ordinal,
            digest,
        } = report;
        if session != self.config.session {
            return Err(LockstepSessionError::WrongSession {
                expected: self.config.session,
                found: session,
            });
        }
        self.check_digest_window(ordinal)?;
        match self.remote.entry(ordinal) {
            std::collections::btree_map::Entry::Occupied(_) => {
                return Err(LockstepSessionError::DuplicateDigest { ordinal });
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(digest);
            }
        }
        self.compare_ready_digests()
    }

    fn check_desync(&self) -> Result<(), LockstepSessionError> {
        match self.desync {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    fn check_digest_window(
        &self,
        ordinal: ControllerPollOrdinal,
    ) -> Result<(), LockstepSessionError> {
        let Some(distance) = ordinal.get().checked_sub(self.next_comparison.get()) else {
            return Err(LockstepSessionError::StaleDigest { ordinal });
        };
        if u64::try_from(self.config.capacity.get()).is_ok_and(|capacity| distance >= capacity) {
            return Err(LockstepSessionError::DigestOutsideWindow {
                ordinal,
                first: self.next_comparison,
            });
        }
        Ok(())
    }

    fn compare_ready_digests(&mut self) -> Result<(), LockstepSessionError> {
        let mut ordinal = self.next_comparison;
        while let (Some(&local), Some(&remote)) =
            (self.local.get(&ordinal), self.remote.get(&ordinal))
        {
            if local != remote {
                let error = LockstepDesyncError(DesyncReport {
                    ordinal,
                    local,
                    remote,
                });
                self.desync = Some(error);
                return Err(error.into());
            }
            self.local.remove(&ordinal);
            self.remote.remove(&ordinal);
            ordinal = ordinal
                .checked_next()
                .expect("local digest admission checked overflow");
            self.next_comparison = ordinal;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(delay: u64, capacity: usize) -> LockstepSessionConfig {
        LockstepSessionConfig {
            session: NetplaySessionId::from_bytes([0xA0; 16]),
            ports: ControllerPortSet::from_ports([ControllerPort::PORT_1]),
            delay: InputDelay::new(delay),
            capacity: NonZeroUsize::new(capacity).unwrap(),
        }
    }

    fn bundle(config: LockstepSessionConfig, ordinal: u64) -> InputBundle {
        InputBundle::try_new(
            config.session,
            ControllerPollOrdinal::new(ordinal),
            config.ports.iter().map(|port| (port, ContInput::default())),
        )
        .unwrap()
    }

    #[test]
    fn lockstep_requires_exact_explicit_startup_and_uses_declared_delay() {
        let config = config(2, 4);
        let zero = ControllerPollOrdinal::ZERO;
        assert!(matches!(
            LoopbackLockstepSession::start(config, &[bundle(config, 0)]),
            Err(LockstepSessionError::StartupLength { found: 1, .. })
        ));
        assert!(matches!(
            LoopbackLockstepSession::start(config, &[bundle(config, 0), bundle(config, 2)]),
            Err(LockstepSessionError::StartupOrdinal { expected, found })
                if expected.get() == 1 && found.get() == 2
        ));
        let wrong_session = LockstepSessionConfig {
            session: NetplaySessionId::from_bytes([0; 16]),
            ..config
        };
        assert!(matches!(
            LoopbackLockstepSession::start(config, &[bundle(wrong_session, 0), bundle(config, 1)]),
            Err(LockstepSessionError::StartupBundle(
                BrokerSubmitError::WrongSession { .. }
            ))
        ));
        let wrong_port = LockstepSessionConfig {
            ports: ControllerPortSet::from_ports([ControllerPort::PORT_2]),
            ..config
        };
        assert!(matches!(
            LoopbackLockstepSession::start(config, &[bundle(config, 0), bundle(wrong_port, 1)]),
            Err(LockstepSessionError::StartupBundle(
                BrokerSubmitError::WrongPorts { .. }
            ))
        ));
        assert!(matches!(
            LoopbackLockstepSession::start(
                LockstepSessionConfig {
                    capacity: NonZeroUsize::new(1).unwrap(),
                    ..config
                },
                &[bundle(config, 0), bundle(config, 1)],
            ),
            Err(LockstepSessionError::StartupExceedsCapacity { .. })
        ));
        // `delay == capacity` would reject `p + delay` as `OutsideWindow` before
        // poll `p` drains, so `start` rejects it up front.
        assert!(matches!(
            LoopbackLockstepSession::start(
                LockstepSessionConfig {
                    capacity: NonZeroUsize::new(2).unwrap(),
                    ..config
                },
                &[bundle(config, 0), bundle(config, 1)],
            ),
            Err(LockstepSessionError::StartupExceedsCapacity { .. })
        ));
        let delay_one_cap_one = LockstepSessionConfig {
            delay: InputDelay::new(1),
            capacity: NonZeroUsize::new(1).unwrap(),
            ..config
        };
        assert!(matches!(
            LoopbackLockstepSession::start(delay_one_cap_one, &[bundle(delay_one_cap_one, 0)]),
            Err(LockstepSessionError::StartupExceedsCapacity { .. })
        ));

        let startup = [bundle(config, 0), bundle(config, 1)];
        let (session, mut source) = LoopbackLockstepSession::start(config, &startup).unwrap();
        let outbound = session
            .capture_local_input(zero, startup[0].inputs())
            .unwrap();
        assert_eq!(outbound, bundle(config, 2));
        assert!(matches!(
            session.capture_local_input(zero, bundle(wrong_port, 0).inputs()),
            Err(LockstepSessionError::WrongPorts { .. })
        ));
        assert!(matches!(
            session
                .capture_local_input(ControllerPollOrdinal::new(u64::MAX - 1), outbound.inputs()),
            Err(LockstepSessionError::OrdinalExhausted)
        ));
        let request = |ordinal| InputPollRequest::new(config.session, ordinal, config.ports);
        for expected in startup {
            assert_eq!(
                source.take_for_poll(request(expected.poll_ordinal())),
                Ok(expected)
            );
        }
        assert_eq!(
            source.take_for_poll(request(outbound.poll_ordinal())),
            Err(InputSourceError::Missing {
                ordinal: outbound.poll_ordinal()
            }),
        );
        session.ingest_bundle(outbound).unwrap();
        assert_eq!(
            source.take_for_poll(request(outbound.poll_ordinal())),
            Ok(outbound)
        );
    }

    #[test]
    fn lockstep_digest_comparison_is_bounded_ordered_and_terminal_on_desync() {
        let config = config(0, 3);
        let (mut session, _) = LoopbackLockstepSession::start(config, &[]).unwrap();
        let zero = ControllerPollOrdinal::ZERO;
        let one = ControllerPollOrdinal::new(1);
        let two = ControllerPollOrdinal::new(2);
        let correct = SimulationStateDigest::from_bytes([0x11; 32]);
        let different = SimulationStateDigest::from_bytes([0x12; 32]);
        let remote = |ordinal, digest| LockstepPollDigest {
            session: config.session,
            ordinal,
            digest,
        };

        assert!(matches!(
            session.record_local_digest(one, correct),
            Err(LockstepSessionError::LocalDigestOrdinal { expected, found }) if expected == zero && found == one
        ));
        for ordinal in [zero, one, two] {
            session.record_local_digest(ordinal, correct).unwrap();
        }
        let three = ControllerPollOrdinal::new(3);
        assert_eq!(
            session.receive_remote_digest(remote(three, different)),
            Err(LockstepSessionError::DigestOutsideWindow {
                ordinal: three,
                first: zero
            }),
        );
        session
            .receive_remote_digest(remote(zero, correct))
            .unwrap();
        assert_eq!(
            session.receive_remote_digest(remote(zero, correct)),
            Err(LockstepSessionError::StaleDigest { ordinal: zero }),
        );
        session
            .receive_remote_digest(remote(two, different))
            .unwrap();
        assert_eq!(
            session.receive_remote_digest(remote(two, correct)),
            Err(LockstepSessionError::DuplicateDigest { ordinal: two }),
        );
        let expected = LockstepDesyncError(DesyncReport {
            ordinal: one,
            local: correct,
            remote: different,
        });
        assert_eq!(
            session.receive_remote_digest(remote(one, different)),
            Err(LockstepSessionError::Desync(expected)),
        );
        assert_eq!(
            session.record_local_digest(three, correct),
            Err(LockstepSessionError::Desync(expected))
        );
        assert_eq!(
            session.ingest_bundle(bundle(config, 3)),
            Err(LockstepSessionError::Desync(expected))
        );
        assert_eq!(
            session.capture_local_input(three, bundle(config, 3).inputs()),
            Err(LockstepSessionError::Desync(expected))
        );
    }
}
