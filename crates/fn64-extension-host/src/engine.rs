//! Deterministic, fuel-metered `wasmi` execution engine for admitted `fn64_v1`
//! WebAssembly extension modules.
//!
//! Each `on_event` call constructs a fresh [`wasmi::Store`] and instance with
//! resource limits and a fresh private 64 KiB linear memory (when declared),
//! reusing the eagerly compiled immutable [`wasmi::Module`]. Fuel is reset to
//! `50_000` units per event with no carry or retry; host calls (`<= 128`) and
//! `put` calls (`<= 64`) are metered independently.

use std::fmt;
use std::sync::Arc;

use wasmi::{
    Caller, CompilationMode, Config, Engine, Error as WasmiError, Linker, Module, Store,
    StoreLimits, StoreLimitsBuilder, TrapCode,
};

use crate::admission::{validate_module_bytes, AdmissionError, AdmittedModuleInfo};
use crate::{
    ENTRY_EXPORT, FUEL_PER_EVENT, IMPORT_MODULE, MAX_CALL_FRAMES, MAX_CELLS, MAX_EFFECTS,
    MAX_HOST_CALLS_PER_EVENT, MAX_MEMORY_BYTES, MAX_PUT_CALLS_PER_EVENT, MAX_VALUE_STACK_BYTES,
    STATE_WORDS,
};

/// Capability grants authorizing `fn64_v1` imports and event dispatch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtensionGrants {
    pub event_vi: bool,
    pub event_poll: bool,
    pub snapshot_cells: bool,
    pub effect_write: bool,
}

/// Scalar width of a granted memory cell or effect target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostValueWidth {
    U8,
    U16,
}

impl HostValueWidth {
    pub const fn max_value(self) -> u16 {
        match self {
            Self::U8 => 0x00FF,
            Self::U16 => 0xFFFF,
        }
    }
}

/// Action kind of a granted effect slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectAction {
    WriteOnce,
    Write,
}

/// Per-effect metadata needed by the host `emit` trampoline to enforce bounds
/// and one-shot latches immediately at call time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectSpec {
    pub width: HostValueWidth,
    pub action: EffectAction,
}

/// Event boundary kind passed as `kind` to `on_event(kind, ordinal, cycles)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum EventKind {
    Vi = 1,
    Poll = 2,
}

impl EventKind {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn token(self) -> &'static str {
        match self {
            Self::Vi => "vi",
            Self::Poll => "poll",
        }
    }
}

/// Owned scalar input snapshot for one deterministic `on_event` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventInput<'a> {
    pub kind: EventKind,
    pub ordinal: u64,
    pub cycles: u64,
    pub cells: &'a [u16],
    pub pads: [u64; 4],
    pub state: [u32; STATE_WORDS],
    pub fired_effects_mask: u16,
}

/// One staged write effect emitted by a VI event (at most one per event).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmittedEffect {
    pub effect_id: u16,
    pub value: u16,
}

/// Committed scalar output returned when `on_event` returns `0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOutput {
    pub next_state: [u32; STATE_WORDS],
    pub emitted_effect: Option<EmittedEffect>,
    pub fuel_consumed: u64,
    pub host_calls: u32,
    pub put_calls: u32,
}

/// Stable fault classification for trapped or rejected extension execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionFaultCode {
    FuelExhausted,
    StackOverflow,
    HostCallLimitExceeded,
    PutCallLimitExceeded,
    UnauthorizedHostCall,
    InvalidCellIndex,
    InvalidPortIndex,
    InvalidStateIndex,
    InvalidEffectId,
    EffectValueOutOfRange,
    DuplicateEmission,
    WriteOnceAlreadyFired,
    NonZeroExit(i32),
    ResourceLimitExceeded,
    InvalidOrdinal,
    WasmTrap,
}

impl ExtensionFaultCode {
    pub const fn token(self) -> &'static str {
        match self {
            Self::FuelExhausted => "fuel-exhausted",
            Self::StackOverflow => "stack-overflow",
            Self::HostCallLimitExceeded => "host-call-limit",
            Self::PutCallLimitExceeded => "put-call-limit",
            Self::UnauthorizedHostCall => "unauthorized-host-call",
            Self::InvalidCellIndex => "invalid-cell-index",
            Self::InvalidPortIndex => "invalid-port-index",
            Self::InvalidStateIndex => "invalid-state-index",
            Self::InvalidEffectId => "invalid-effect-id",
            Self::EffectValueOutOfRange => "effect-value-out-of-range",
            Self::DuplicateEmission => "duplicate-emission",
            Self::WriteOnceAlreadyFired => "write-once-already-fired",
            Self::NonZeroExit(_) => "nonzero-exit",
            Self::ResourceLimitExceeded => "resource-limit",
            Self::InvalidOrdinal => "invalid-ordinal",
            Self::WasmTrap => "wasm-trap",
        }
    }
}

/// Structured fault reported when an extension traps, exhausts budget, or
/// returns nonzero. Pending state and effects are discarded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct ExtensionFault {
    pub module_prefix: String,
    pub kind: EventKind,
    pub ordinal: u64,
    pub code: ExtensionFaultCode,
    pub detail: String,
}

impl fmt::Display for ExtensionFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "extension {} fault on {} #{}: {} ({})",
            self.module_prefix,
            self.kind.token(),
            self.ordinal,
            self.code.token(),
            self.detail
        )
    }
}

/// Compilation error combining structural admission and engine compilation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompileError {
    #[error(transparent)]
    Admission(#[from] AdmissionError),
    #[error("effect count {count} exceeds limit {MAX_EFFECTS}")]
    TooManyEffects { count: usize },
    #[error("wasmi compilation failed: {detail}")]
    EngineCompile { detail: String },
}

/// Precompiled, immutable `fn64_v1` extension ready for isolated per-event
/// execution on fresh stores.
#[derive(Clone)]
pub struct CompiledExtension {
    engine: Arc<Engine>,
    module: Module,
    info: AdmittedModuleInfo,
    grants: ExtensionGrants,
    effects: Vec<EffectSpec>,
    module_prefix: String,
}

impl fmt::Debug for CompiledExtension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledExtension")
            .field("module_prefix", &self.module_prefix)
            .field("grants", &self.grants)
            .field("effects_len", &self.effects.len())
            .finish()
    }
}

struct HostCallState {
    limiter: StoreLimits,
    grants: ExtensionGrants,
    kind: EventKind,
    cells: Vec<u16>,
    pads: [u64; 4],
    effects: Vec<EffectSpec>,
    fired_effects_mask: u16,
    pending_state: [u32; STATE_WORDS],
    emitted_effect: Option<EmittedEffect>,
    host_calls: u32,
    put_calls: u32,
    fault: Option<(ExtensionFaultCode, String)>,
}

impl HostCallState {
    fn record_fault(&mut self, code: ExtensionFaultCode, detail: impl Into<String>) -> WasmiError {
        let detail = detail.into();
        if self.fault.is_none() {
            self.fault = Some((code, detail.clone()));
        }
        WasmiError::new(detail)
    }

    fn charge_host_call(&mut self) -> Result<(), WasmiError> {
        self.host_calls = self.host_calls.saturating_add(1);
        if self.host_calls > MAX_HOST_CALLS_PER_EVENT {
            return Err(self.record_fault(
                ExtensionFaultCode::HostCallLimitExceeded,
                format!("host call count exceeded limit {MAX_HOST_CALLS_PER_EVENT}"),
            ));
        }
        Ok(())
    }
}

fn build_engine() -> Engine {
    let mut config = Config::default();
    config
        .compilation_mode(CompilationMode::Eager)
        .consume_fuel(true)
        .allow_start_fn(false)
        .ignore_custom_sections(false)
        .set_max_recursion_depth(MAX_CALL_FRAMES)
        .set_min_stack_height(4 * 1024)
        .set_max_stack_height(MAX_VALUE_STACK_BYTES)
        .set_max_cached_stacks(1)
        .floats(false)
        .wasm_mutable_global(false)
        .wasm_sign_extension(false)
        .wasm_saturating_float_to_int(false)
        .wasm_multi_value(false)
        .wasm_multi_memory(false)
        .wasm_bulk_memory(false)
        .wasm_reference_types(false)
        .wasm_tail_call(false)
        .wasm_extended_const(false)
        .wasm_custom_page_sizes(false)
        .wasm_wide_arithmetic(false);
    Engine::new(&config)
}

fn encode_hex_prefix_12(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(12);
    for &b in &bytes[..6] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

impl CompiledExtension {
    /// Admit and eagerly compile `wasm_bytes` under `grants` and `effects`.
    /// Never instantiates the module or runs guest code.
    pub fn compile(
        wasm_bytes: &[u8],
        grants: ExtensionGrants,
        effects: Vec<EffectSpec>,
        expected_sha256: Option<[u8; 32]>,
    ) -> Result<Self, CompileError> {
        if effects.len() > MAX_EFFECTS {
            return Err(CompileError::TooManyEffects {
                count: effects.len(),
            });
        }
        let info = validate_module_bytes(wasm_bytes, grants, expected_sha256)?;
        let engine = Arc::new(build_engine());
        let module = Module::new(&engine, wasm_bytes).map_err(|e| CompileError::EngineCompile {
            detail: e.to_string(),
        })?;
        let module_prefix = encode_hex_prefix_12(&info.module_sha256);
        Ok(Self {
            engine,
            module,
            info,
            grants,
            effects,
            module_prefix,
        })
    }

    pub fn info(&self) -> &AdmittedModuleInfo {
        &self.info
    }

    pub fn grants(&self) -> ExtensionGrants {
        self.grants
    }

    pub fn module_sha256(&self) -> [u8; 32] {
        self.info.module_sha256
    }

    pub fn module_prefix(&self) -> &str {
        &self.module_prefix
    }

    /// Execute one deterministic `on_event` boundary on a fresh `Store` and
    /// fresh instance with `FUEL_PER_EVENT` fuel and strict resource limits.
    pub fn execute_event(&self, input: &EventInput<'_>) -> Result<EventOutput, ExtensionFault> {
        let make_fault = |code: ExtensionFaultCode, detail: String| ExtensionFault {
            module_prefix: self.module_prefix.clone(),
            kind: input.kind,
            ordinal: input.ordinal,
            code,
            detail,
        };

        if input.ordinal == 0 || i64::try_from(input.ordinal).is_err() {
            return Err(make_fault(
                ExtensionFaultCode::InvalidOrdinal,
                format!("event ordinal {} outside 1..=i64::MAX", input.ordinal),
            ));
        }
        if input.cells.len() > MAX_CELLS {
            return Err(make_fault(
                ExtensionFaultCode::ResourceLimitExceeded,
                format!("cell snapshot len {} exceeds {MAX_CELLS}", input.cells.len()),
            ));
        }
        match input.kind {
            EventKind::Vi if !self.grants.event_vi => {
                return Err(make_fault(
                    ExtensionFaultCode::UnauthorizedHostCall,
                    "VI event dispatched without event.vi grant".into(),
                ));
            }
            EventKind::Poll if !self.grants.event_poll => {
                return Err(make_fault(
                    ExtensionFaultCode::UnauthorizedHostCall,
                    "poll event dispatched without event.poll grant".into(),
                ));
            }
            _ => {}
        }

        let limiter = StoreLimitsBuilder::new()
            .memory_size(MAX_MEMORY_BYTES)
            .instances(1)
            .memories(1)
            .tables(0)
            .table_elements(0)
            .trap_on_grow_failure(true)
            .build();

        let host_state = HostCallState {
            limiter,
            grants: self.grants,
            kind: input.kind,
            cells: input.cells.to_vec(),
            pads: input.pads,
            effects: self.effects.clone(),
            fired_effects_mask: input.fired_effects_mask,
            pending_state: input.state,
            emitted_effect: None,
            host_calls: 0,
            put_calls: 0,
            fault: None,
        };

        let mut store = Store::new(&self.engine, host_state);
        store.limiter(|data| &mut data.limiter);
        store.set_fuel(FUEL_PER_EVENT).map_err(|e| {
            make_fault(
                ExtensionFaultCode::ResourceLimitExceeded,
                format!("failed to arm fuel budget: {e}"),
            )
        })?;

        let mut linker = Linker::<HostCallState>::new(&self.engine);
        register_host_imports(&mut linker, self.grants).map_err(|e| {
            make_fault(
                ExtensionFaultCode::ResourceLimitExceeded,
                format!("failed to register fn64_v1 imports: {e}"),
            )
        })?;

        let instance = linker
            .instantiate_and_start(&mut store, &self.module)
            .map_err(|e| {
                make_fault(
                    ExtensionFaultCode::ResourceLimitExceeded,
                    format!("instantiation failed: {e}"),
                )
            })?;

        let entry = instance
            .get_typed_func::<(i32, i64, i64), i32>(&store, ENTRY_EXPORT)
            .map_err(|e| {
                make_fault(
                    ExtensionFaultCode::WasmTrap,
                    format!("missing typed export `{ENTRY_EXPORT}`: {e}"),
                )
            })?;

        let call_result = entry.call(
            &mut store,
            (
                input.kind.as_i32(),
                input.ordinal as i64,
                input.cycles as i64,
            ),
        );

        let remaining_fuel = store.get_fuel().unwrap_or(0);
        let fuel_consumed = FUEL_PER_EVENT.saturating_sub(remaining_fuel);
        let data = store.into_data();

        match call_result {
            Ok(0) => Ok(EventOutput {
                next_state: data.pending_state,
                emitted_effect: data.emitted_effect,
                fuel_consumed,
                host_calls: data.host_calls,
                put_calls: data.put_calls,
            }),
            Ok(rc) => Err(make_fault(
                ExtensionFaultCode::NonZeroExit(rc),
                format!("on_event returned nonzero exit code {rc}"),
            )),
            Err(err) => {
                if let Some((code, detail)) = data.fault {
                    return Err(make_fault(code, detail));
                }
                let code = match err.as_trap_code() {
                    Some(TrapCode::OutOfFuel) => ExtensionFaultCode::FuelExhausted,
                    Some(TrapCode::StackOverflow) => ExtensionFaultCode::StackOverflow,
                    _ => ExtensionFaultCode::WasmTrap,
                };
                Err(make_fault(code, err.to_string()))
            }
        }
    }
}

fn register_host_imports(
    linker: &mut Linker<HostCallState>,
    grants: ExtensionGrants,
) -> Result<(), WasmiError> {
    linker.func_wrap(
        IMPORT_MODULE,
        "get",
        |mut caller: Caller<'_, HostCallState>, index: i32| -> Result<i32, WasmiError> {
            let state = caller.data_mut();
            state.charge_host_call()?;
            let Ok(idx) = usize::try_from(index) else {
                return Err(state.record_fault(
                    ExtensionFaultCode::InvalidStateIndex,
                    format!("state index {index} out of 0..{STATE_WORDS}"),
                ));
            };
            let Some(&word) = state.pending_state.get(idx) else {
                return Err(state.record_fault(
                    ExtensionFaultCode::InvalidStateIndex,
                    format!("state index {idx} out of 0..{STATE_WORDS}"),
                ));
            };
            Ok(word as i32)
        },
    )?;

    linker.func_wrap(
        IMPORT_MODULE,
        "put",
        |mut caller: Caller<'_, HostCallState>, index: i32, value: i32| -> Result<(), WasmiError> {
            let state = caller.data_mut();
            state.charge_host_call()?;
            state.put_calls = state.put_calls.saturating_add(1);
            if state.put_calls > MAX_PUT_CALLS_PER_EVENT {
                return Err(state.record_fault(
                    ExtensionFaultCode::PutCallLimitExceeded,
                    format!("put call count exceeded limit {MAX_PUT_CALLS_PER_EVENT}"),
                ));
            }
            let Ok(idx) = usize::try_from(index) else {
                return Err(state.record_fault(
                    ExtensionFaultCode::InvalidStateIndex,
                    format!("state index {index} out of 0..{STATE_WORDS}"),
                ));
            };
            let Some(slot) = state.pending_state.get_mut(idx) else {
                return Err(state.record_fault(
                    ExtensionFaultCode::InvalidStateIndex,
                    format!("state index {idx} out of 0..{STATE_WORDS}"),
                ));
            };
            *slot = value as u32;
            Ok(())
        },
    )?;

    if grants.snapshot_cells {
        linker.func_wrap(
            IMPORT_MODULE,
            "cell",
            |mut caller: Caller<'_, HostCallState>, cell_id: i32| -> Result<i32, WasmiError> {
                let state = caller.data_mut();
                state.charge_host_call()?;
                if state.kind != EventKind::Vi || !state.grants.snapshot_cells {
                    return Err(state.record_fault(
                        ExtensionFaultCode::UnauthorizedHostCall,
                        "cell() is only permitted during VI events with snapshot.cells grant",
                    ));
                }
                let Ok(idx) = usize::try_from(cell_id) else {
                    return Err(state.record_fault(
                        ExtensionFaultCode::InvalidCellIndex,
                        format!("cell index {cell_id} is negative"),
                    ));
                };
                let Some(&val) = state.cells.get(idx) else {
                    return Err(state.record_fault(
                        ExtensionFaultCode::InvalidCellIndex,
                        format!("cell index {idx} out of bounds (len {})", state.cells.len()),
                    ));
                };
                Ok(i32::from(val))
            },
        )?;
    }

    if grants.event_poll {
        linker.func_wrap(
            IMPORT_MODULE,
            "pad",
            |mut caller: Caller<'_, HostCallState>, port: i32| -> Result<i64, WasmiError> {
                let state = caller.data_mut();
                state.charge_host_call()?;
                if state.kind != EventKind::Poll || !state.grants.event_poll {
                    return Err(state.record_fault(
                        ExtensionFaultCode::UnauthorizedHostCall,
                        "pad() is only permitted during poll events with event.poll grant",
                    ));
                }
                let Ok(idx) = usize::try_from(port) else {
                    return Err(state.record_fault(
                        ExtensionFaultCode::InvalidPortIndex,
                        format!("controller port {port} outside 0..4"),
                    ));
                };
                let Some(&word) = state.pads.get(idx) else {
                    return Err(state.record_fault(
                        ExtensionFaultCode::InvalidPortIndex,
                        format!("controller port {idx} outside 0..4"),
                    ));
                };
                Ok(word as i64)
            },
        )?;
    }

    if grants.effect_write {
        linker.func_wrap(
            IMPORT_MODULE,
            "emit",
            |mut caller: Caller<'_, HostCallState>,
             effect_id: i32,
             value: i32|
             -> Result<(), WasmiError> {
                let state = caller.data_mut();
                state.charge_host_call()?;
                if state.kind != EventKind::Vi || !state.grants.effect_write {
                    return Err(state.record_fault(
                        ExtensionFaultCode::UnauthorizedHostCall,
                        "emit() is only permitted during VI events with effect.write grant",
                    ));
                }
                if state.emitted_effect.is_some() {
                    return Err(state.record_fault(
                        ExtensionFaultCode::DuplicateEmission,
                        "at most one effect emission is allowed per VI event",
                    ));
                }
                let Ok(idx) = usize::try_from(effect_id) else {
                    return Err(state.record_fault(
                        ExtensionFaultCode::InvalidEffectId,
                        format!("effect ID {effect_id} is negative"),
                    ));
                };
                let Some(&spec) = state.effects.get(idx) else {
                    return Err(state.record_fault(
                        ExtensionFaultCode::InvalidEffectId,
                        format!(
                            "effect ID {idx} out of bounds (len {})",
                            state.effects.len()
                        ),
                    ));
                };
                let raw = value as u32;
                let max = u32::from(spec.width.max_value());
                if raw > max {
                    return Err(state.record_fault(
                        ExtensionFaultCode::EffectValueOutOfRange,
                        format!(
                            "effect {idx} value {raw:#x} exceeds width max {max:#x}"
                        ),
                    ));
                }
                if spec.action == EffectAction::WriteOnce
                    && (state.fired_effects_mask & (1u16 << idx)) != 0
                {
                    return Err(state.record_fault(
                        ExtensionFaultCode::WriteOnceAlreadyFired,
                        format!("write-once effect {idx} already fired"),
                    ));
                }
                state.emitted_effect = Some(EmittedEffect {
                    effect_id: idx as u16,
                    value: raw as u16,
                });
                Ok(())
            },
        )?;
    }

    Ok(())
}
