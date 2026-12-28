//! Pre-allocation structural admission and integer-core policy validation over
//! raw WebAssembly binaries using pinned `wasmparser`.
//!
//! Every original declared section count, type signature, import capability,
//! memory bound, active data bound, export surface, local count, control
//! nesting depth, and operator allowlist is verified BEFORE compilation or
//! instantiation.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};
use wasmparser::{
    CompositeInnerType, DataKind, ExternalKind, Operator, Parser, Payload, TypeRef, ValType,
    Validator, WasmFeatures,
};

use crate::{
    ExtensionGrants, ENTRY_EXPORT, IMPORT_MODULE, MAX_ACTIVE_DATA_BYTES, MAX_CONTROL_NESTING,
    MAX_FUNCTIONS, MAX_LOCALS_PER_FUNCTION, MAX_MEMORY_BYTES, MAX_MEMORY_PAGES, MAX_MODULE_BYTES,
    MAX_PARAMS_PER_FUNCTION, MAX_TOTAL_OPERATORS, MAX_TYPES,
};

/// Verified structural summary of an admitted WASM extension module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedModuleInfo {
    pub module_sha256: [u8; 32],
    pub byte_len: usize,
    pub imported_functions: Vec<String>,
    pub internal_function_count: usize,
    pub total_operator_count: usize,
    pub has_private_memory: bool,
    pub active_data_bytes: usize,
}

/// Deterministic, typed refusal returned when a WASM module fails admission.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdmissionError {
    #[error("WASM module size {actual} exceeds {MAX_MODULE_BYTES}-byte limit")]
    ModuleTooLarge { actual: usize },
    #[error("WASM module SHA-256 mismatch")]
    Sha256Mismatch,
    #[error("malformed or non-conforming WASM binary: {detail}")]
    InvalidBinary { detail: String },
    #[error("disallowed WASM feature or section: {section}")]
    DisallowedSection { section: &'static str },
    #[error("type count {count} exceeds limit {MAX_TYPES}")]
    TooManyTypes { count: usize },
    #[error("function count {count} (including imports) exceeds limit {MAX_FUNCTIONS}")]
    TooManyFunctions { count: usize },
    #[error("type {type_index}: parameter count {count} exceeds limit {MAX_PARAMS_PER_FUNCTION}")]
    TooManyParams { type_index: usize, count: usize },
    #[error("type {type_index}: multi-value return count {count} is disallowed (at most 1)")]
    TooManyResults { type_index: usize, count: usize },
    #[error("non-integer value type `{kind}` is forbidden (integer core i32/i64 only)")]
    DisallowedValueType { kind: String },
    #[error("unsupported import `{module}.{name}` ({detail})")]
    DisallowedImport {
        module: String,
        name: String,
        detail: String,
    },
    #[error("duplicate import `{IMPORT_MODULE}.{name}`")]
    DuplicateImport { name: String },
    #[error("import `{IMPORT_MODULE}.{name}` requires grant `{required_grant}`")]
    UngrantedImport {
        name: &'static str,
        required_grant: &'static str,
    },
    #[error("invalid linear memory declaration: {detail}")]
    InvalidMemory { detail: String },
    #[error("invalid global declaration: {detail}")]
    InvalidGlobal { detail: String },
    #[error("invalid export surface: {detail}")]
    InvalidExport { detail: String },
    #[error("invalid data segment: {detail}")]
    InvalidDataSegment { detail: String },
    #[error("function {func_index}: local count {count} exceeds limit {MAX_LOCALS_PER_FUNCTION}")]
    TooManyLocals { func_index: usize, count: usize },
    #[error("function {func_index}: control nesting depth {depth} exceeds limit {MAX_CONTROL_NESTING}")]
    ControlNestingExceeded { func_index: usize, depth: usize },
    #[error("total decoded operator count exceeds limit {MAX_TOTAL_OPERATORS}")]
    TooManyOperators,
    #[error("function {func_index}: disallowed WASM operator `{op}`")]
    DisallowedOperator { func_index: usize, op: String },
}

/// Core integer-only `wasmparser::WasmFeatures` configuration.
///
/// Explicitly disables floats, SIMD, relaxed SIMD, threads/atomics, reference
/// types, GC, mutable globals, memory64, multi-memory, bulk memory,
/// multi-value, tail calls, extended const, saturating float-to-int, sign
/// extension, exceptions, custom page sizes, wide arithmetic, and components.
pub(crate) fn integer_core_wasm_features() -> WasmFeatures {
    WasmFeatures::empty()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SimpleFuncType {
    params: Vec<ValType>,
    results: Vec<ValType>,
}

fn ensure_integer_val_type(ty: ValType) -> Result<(), AdmissionError> {
    match ty {
        ValType::I32 | ValType::I64 => Ok(()),
        other => Err(AdmissionError::DisallowedValueType {
            kind: format!("{other:?}"),
        }),
    }
}

fn expected_import_signature(
    name: &str,
    grants: ExtensionGrants,
) -> Result<(&'static [ValType], &'static [ValType]), AdmissionError> {
    match name {
        "cell" => {
            if !grants.snapshot_cells {
                return Err(AdmissionError::UngrantedImport {
                    name: "cell",
                    required_grant: "snapshot.cells",
                });
            }
            Ok((&[ValType::I32], &[ValType::I32]))
        }
        "pad" => {
            if !grants.event_poll {
                return Err(AdmissionError::UngrantedImport {
                    name: "pad",
                    required_grant: "event.poll",
                });
            }
            Ok((&[ValType::I32], &[ValType::I64]))
        }
        "get" => Ok((&[ValType::I32], &[ValType::I32])),
        "put" => Ok((&[ValType::I32, ValType::I32], &[])),
        "emit" => {
            if !grants.effect_write {
                return Err(AdmissionError::UngrantedImport {
                    name: "emit",
                    required_grant: "effect.write",
                });
            }
            Ok((&[ValType::I32, ValType::I32], &[]))
        }
        other => Err(AdmissionError::DisallowedImport {
            module: IMPORT_MODULE.to_owned(),
            name: other.to_owned(),
            detail: "unknown fn64_v1 host import".into(),
        }),
    }
}

fn is_allowed_integer_operator(op: &Operator<'_>) -> bool {
    matches!(
        op,
        // Control flow (no call_indirect, no return_call, no exceptions)
        Operator::Unreachable
            | Operator::Nop
            | Operator::Block { .. }
            | Operator::Loop { .. }
            | Operator::If { .. }
            | Operator::Else
            | Operator::End
            | Operator::Br { .. }
            | Operator::BrIf { .. }
            | Operator::BrTable { .. }
            | Operator::Return
            | Operator::Call { .. }
            // Parametric
            | Operator::Drop
            | Operator::Select
            // Variable (immutable globals only: no GlobalSet)
            | Operator::LocalGet { .. }
            | Operator::LocalSet { .. }
            | Operator::LocalTee { .. }
            | Operator::GlobalGet { .. }
            // Memory load/store (integer only, memory 0, no MemoryGrow, no bulk memory)
            | Operator::I32Load { .. }
            | Operator::I64Load { .. }
            | Operator::I32Load8S { .. }
            | Operator::I32Load8U { .. }
            | Operator::I32Load16S { .. }
            | Operator::I32Load16U { .. }
            | Operator::I64Load8S { .. }
            | Operator::I64Load8U { .. }
            | Operator::I64Load16S { .. }
            | Operator::I64Load16U { .. }
            | Operator::I64Load32S { .. }
            | Operator::I64Load32U { .. }
            | Operator::I32Store { .. }
            | Operator::I64Store { .. }
            | Operator::I32Store8 { .. }
            | Operator::I32Store16 { .. }
            | Operator::I64Store8 { .. }
            | Operator::I64Store16 { .. }
            | Operator::I64Store32 { .. }
            | Operator::MemorySize { .. }
            // Integer constants
            | Operator::I32Const { .. }
            | Operator::I64Const { .. }
            // Integer comparisons
            | Operator::I32Eqz
            | Operator::I32Eq
            | Operator::I32Ne
            | Operator::I32LtS
            | Operator::I32LtU
            | Operator::I32GtS
            | Operator::I32GtU
            | Operator::I32LeS
            | Operator::I32LeU
            | Operator::I32GeS
            | Operator::I32GeU
            | Operator::I64Eqz
            | Operator::I64Eq
            | Operator::I64Ne
            | Operator::I64LtS
            | Operator::I64LtU
            | Operator::I64GtS
            | Operator::I64GtU
            | Operator::I64LeS
            | Operator::I64LeU
            | Operator::I64GeS
            | Operator::I64GeU
            // i32 arithmetic & bitwise
            | Operator::I32Clz
            | Operator::I32Ctz
            | Operator::I32Popcnt
            | Operator::I32Add
            | Operator::I32Sub
            | Operator::I32Mul
            | Operator::I32DivS
            | Operator::I32DivU
            | Operator::I32RemS
            | Operator::I32RemU
            | Operator::I32And
            | Operator::I32Or
            | Operator::I32Xor
            | Operator::I32Shl
            | Operator::I32ShrS
            | Operator::I32ShrU
            | Operator::I32Rotl
            | Operator::I32Rotr
            // i64 arithmetic & bitwise
            | Operator::I64Clz
            | Operator::I64Ctz
            | Operator::I64Popcnt
            | Operator::I64Add
            | Operator::I64Sub
            | Operator::I64Mul
            | Operator::I64DivS
            | Operator::I64DivU
            | Operator::I64RemS
            | Operator::I64RemU
            | Operator::I64And
            | Operator::I64Or
            | Operator::I64Xor
            | Operator::I64Shl
            | Operator::I64ShrS
            | Operator::I64ShrU
            | Operator::I64Rotl
            | Operator::I64Rotr
            // Integer conversions
            | Operator::I32WrapI64
            | Operator::I64ExtendI32S
            | Operator::I64ExtendI32U
    )
}

/// Strictly validate `wasm_bytes` against all M4.1/M4.2 structural, feature,
/// import, export, memory, and operator constraints before compilation.
pub fn validate_module_bytes(
    wasm_bytes: &[u8],
    grants: ExtensionGrants,
    expected_sha256: Option<[u8; 32]>,
) -> Result<AdmittedModuleInfo, AdmissionError> {
    if wasm_bytes.len() > MAX_MODULE_BYTES {
        return Err(AdmissionError::ModuleTooLarge {
            actual: wasm_bytes.len(),
        });
    }
    let module_sha256: [u8; 32] = Sha256::digest(wasm_bytes).into();
    if let Some(expected) = expected_sha256 {
        if expected != module_sha256 {
            return Err(AdmissionError::Sha256Mismatch);
        }
    }

    let mut validator = Validator::new_with_features(integer_core_wasm_features());
    let mut types: Vec<SimpleFuncType> = Vec::new();
    let mut func_type_indices: Vec<u32> = Vec::new();
    let mut imported_functions: Vec<String> = Vec::new();
    let mut seen_imports: BTreeSet<String> = BTreeSet::new();
    let mut internal_function_count: usize = 0;
    let mut memory_count: usize = 0;
    let mut active_data_bytes: usize = 0;
    let mut found_on_event_export = false;
    let mut total_operator_count: usize = 0;
    let mut defined_body_index: usize = 0;
    let mut saw_end = false;

    for payload in Parser::new(0).parse_all(wasm_bytes) {
        let payload = payload.map_err(|e| AdmissionError::InvalidBinary {
            detail: e.to_string(),
        })?;
        match payload {
            Payload::Version {
                num,
                encoding,
                range,
            } => {
                if encoding != wasmparser::Encoding::Module {
                    return Err(AdmissionError::DisallowedSection {
                        section: "component-model",
                    });
                }
                validator
                    .version(num, encoding, &range)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
            }
            Payload::TypeSection(reader) => {
                let count = reader.count() as usize;
                if count > MAX_TYPES {
                    return Err(AdmissionError::TooManyTypes { count });
                }
                validator
                    .type_section(&reader)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                for group in reader {
                    let group = group.map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    for sub in group.into_types() {
                        let type_index = types.len();
                        if type_index >= MAX_TYPES {
                            return Err(AdmissionError::TooManyTypes {
                                count: type_index + 1,
                            });
                        }
                        if !sub.is_final || !sub.supertype_idx.is_none() {
                            return Err(AdmissionError::DisallowedSection {
                                section: "gc-subtype",
                            });
                        }
                        let CompositeInnerType::Func(func_ty) = sub.composite_type.inner else {
                            return Err(AdmissionError::DisallowedSection {
                                section: "non-func-type",
                            });
                        };
                        if func_ty.params().len() > MAX_PARAMS_PER_FUNCTION {
                            return Err(AdmissionError::TooManyParams {
                                type_index,
                                count: func_ty.params().len(),
                            });
                        }
                        if func_ty.results().len() > 1 {
                            return Err(AdmissionError::TooManyResults {
                                type_index,
                                count: func_ty.results().len(),
                            });
                        }
                        for &p in func_ty.params() {
                            ensure_integer_val_type(p)?;
                        }
                        for &r in func_ty.results() {
                            ensure_integer_val_type(r)?;
                        }
                        types.push(SimpleFuncType {
                            params: func_ty.params().to_vec(),
                            results: func_ty.results().to_vec(),
                        });
                    }
                }
            }
            Payload::ImportSection(reader) => {
                let count = reader.count() as usize;
                if count > MAX_FUNCTIONS {
                    return Err(AdmissionError::TooManyFunctions { count });
                }
                validator
                    .import_section(&reader)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                for import in reader {
                    let import = import.map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    if import.module != IMPORT_MODULE {
                        return Err(AdmissionError::DisallowedImport {
                            module: import.module.to_owned(),
                            name: import.name.to_owned(),
                            detail: format!("only `{IMPORT_MODULE}` imports are allowed"),
                        });
                    }
                    let TypeRef::Func(type_idx) = import.ty else {
                        return Err(AdmissionError::DisallowedImport {
                            module: import.module.to_owned(),
                            name: import.name.to_owned(),
                            detail: "only function imports are permitted (no imported memory/table/global)".into(),
                        });
                    };
                    if !seen_imports.insert(import.name.to_owned()) {
                        return Err(AdmissionError::DuplicateImport {
                            name: import.name.to_owned(),
                        });
                    }
                    let (exp_params, exp_results) = expected_import_signature(import.name, grants)?;
                    let Some(actual_ty) = types.get(type_idx as usize) else {
                        return Err(AdmissionError::InvalidBinary {
                            detail: format!("import `{}` references invalid type {type_idx}", import.name),
                        });
                    };
                    if actual_ty.params.as_slice() != exp_params
                        || actual_ty.results.as_slice() != exp_results
                    {
                        return Err(AdmissionError::DisallowedImport {
                            module: import.module.to_owned(),
                            name: import.name.to_owned(),
                            detail: "import signature does not match fn64_v1 ABI".into(),
                        });
                    }
                    func_type_indices.push(type_idx);
                    imported_functions.push(import.name.to_owned());
                    if func_type_indices.len() > MAX_FUNCTIONS {
                        return Err(AdmissionError::TooManyFunctions {
                            count: func_type_indices.len(),
                        });
                    }
                }
            }
            Payload::FunctionSection(reader) => {
                let count = reader.count() as usize;
                let total = func_type_indices.len().saturating_add(count);
                if total > MAX_FUNCTIONS {
                    return Err(AdmissionError::TooManyFunctions { count: total });
                }
                validator
                    .function_section(&reader)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                internal_function_count = count;
                for type_idx in reader {
                    let type_idx = type_idx.map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    func_type_indices.push(type_idx);
                }
            }
            Payload::TableSection(_) => {
                return Err(AdmissionError::DisallowedSection { section: "table" });
            }
            Payload::MemorySection(reader) => {
                let count = reader.count() as usize;
                if count > 1 {
                    return Err(AdmissionError::InvalidMemory {
                        detail: format!("expected at most 1 private memory, found {count}"),
                    });
                }
                validator
                    .memory_section(&reader)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                for mem in reader {
                    let mem = mem.map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    if mem.memory64 {
                        return Err(AdmissionError::InvalidMemory {
                            detail: "memory64 is forbidden".into(),
                        });
                    }
                    if mem.shared {
                        return Err(AdmissionError::InvalidMemory {
                            detail: "shared/atomic memory is forbidden".into(),
                        });
                    }
                    if mem.page_size_log2.is_some() {
                        return Err(AdmissionError::InvalidMemory {
                            detail: "custom page sizes are forbidden".into(),
                        });
                    }
                    if mem.initial != MAX_MEMORY_PAGES || mem.maximum != Some(MAX_MEMORY_PAGES) {
                        return Err(AdmissionError::InvalidMemory {
                            detail: format!(
                                "private memory must declare explicit min=max=1 page (64 KiB), got min={} max={:?}",
                                mem.initial, mem.maximum
                            ),
                        });
                    }
                    memory_count += 1;
                }
            }
            Payload::TagSection(_) => {
                return Err(AdmissionError::DisallowedSection { section: "tag" });
            }
            Payload::GlobalSection(reader) => {
                if reader.count() as usize > MAX_LOCALS_PER_FUNCTION {
                    return Err(AdmissionError::InvalidGlobal {
                        detail: format!("too many globals ({})", reader.count()),
                    });
                }
                validator
                    .global_section(&reader)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                for global in reader {
                    let global = global.map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    if global.ty.mutable {
                        return Err(AdmissionError::InvalidGlobal {
                            detail: "mutable globals are forbidden".into(),
                        });
                    }
                    ensure_integer_val_type(global.ty.content_type)?;
                    let mut ops = global.init_expr.get_operators_reader();
                    let first = ops.read().map_err(|e| AdmissionError::InvalidGlobal {
                        detail: e.to_string(),
                    })?;
                    match first {
                        Operator::I32Const { .. } | Operator::I64Const { .. } => {}
                        other => {
                            return Err(AdmissionError::InvalidGlobal {
                                detail: format!("unsupported global init operator `{other:?}`"),
                            });
                        }
                    }
                    let end = ops.read().map_err(|e| AdmissionError::InvalidGlobal {
                        detail: e.to_string(),
                    })?;
                    if !matches!(end, Operator::End) || !ops.eof() {
                        return Err(AdmissionError::InvalidGlobal {
                            detail: "global init expr must be a single integer constant".into(),
                        });
                    }
                }
            }
            Payload::ExportSection(reader) => {
                if reader.count() != 1 {
                    return Err(AdmissionError::InvalidExport {
                        detail: format!(
                            "expected exactly 1 export `{ENTRY_EXPORT}`, found {}",
                            reader.count()
                        ),
                    });
                }
                validator
                    .export_section(&reader)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                for export in reader {
                    let export = export.map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    if export.name != ENTRY_EXPORT || export.kind != ExternalKind::Func {
                        return Err(AdmissionError::InvalidExport {
                            detail: format!(
                                "sole export must be function `{ENTRY_EXPORT}`, found {:?} `{}`",
                                export.kind, export.name
                            ),
                        });
                    }
                    let Some(&type_idx) = func_type_indices.get(export.index as usize) else {
                        return Err(AdmissionError::InvalidExport {
                            detail: format!(
                                "`{ENTRY_EXPORT}` references unknown function {}",
                                export.index
                            ),
                        });
                    };
                    let Some(ty) = types.get(type_idx as usize) else {
                        return Err(AdmissionError::InvalidExport {
                            detail: "export function type index out of range".into(),
                        });
                    };
                    if ty.params.as_slice() != [ValType::I32, ValType::I64, ValType::I64]
                        || ty.results.as_slice() != [ValType::I32]
                    {
                        return Err(AdmissionError::InvalidExport {
                            detail: format!(
                                "`{ENTRY_EXPORT}` must have signature (i32, i64, i64) -> i32"
                            ),
                        });
                    }
                    found_on_event_export = true;
                }
            }
            Payload::StartSection { .. } => {
                return Err(AdmissionError::DisallowedSection { section: "start" });
            }
            Payload::ElementSection(_) => {
                return Err(AdmissionError::DisallowedSection { section: "element" });
            }
            Payload::DataCountSection { .. } => {
                return Err(AdmissionError::DisallowedSection {
                    section: "data-count",
                });
            }
            Payload::CodeSectionStart { count, range, .. } => {
                if count as usize != internal_function_count {
                    return Err(AdmissionError::InvalidBinary {
                        detail: format!(
                            "code section count {count} != function section count {internal_function_count}"
                        ),
                    });
                }
                validator
                    .code_section_start(count, &range)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
            }
            Payload::CodeSectionEntry(body) => {
                let func_index = imported_functions.len() + defined_body_index;
                defined_body_index += 1;

                // Validate declared local count BEFORE decoding locals or body.
                let locals_reader = body.get_locals_reader().map_err(|e| {
                    AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    }
                })?;
                let mut total_locals: usize = 0;
                for local in locals_reader {
                    let (repeat, val_ty) = local.map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    ensure_integer_val_type(val_ty)?;
                    total_locals = total_locals.saturating_add(repeat as usize);
                    if total_locals > MAX_LOCALS_PER_FUNCTION {
                        return Err(AdmissionError::TooManyLocals {
                            func_index,
                            count: total_locals,
                        });
                    }
                }

                // Walk operators, enforcing allowlist, control nesting <= 64,
                // and aggregate decoded operator cap <= 32,768.
                let mut ops_reader = body.get_operators_reader().map_err(|e| {
                    AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    }
                })?;
                let mut control_depth: usize = 0;
                while !ops_reader.eof() {
                    let op = ops_reader.read().map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    total_operator_count = total_operator_count.saturating_add(1);
                    if total_operator_count > MAX_TOTAL_OPERATORS {
                        return Err(AdmissionError::TooManyOperators);
                    }
                    if !is_allowed_integer_operator(&op) {
                        return Err(AdmissionError::DisallowedOperator {
                            func_index,
                            op: format!("{op:?}"),
                        });
                    }
                    match op {
                        Operator::Block { .. } | Operator::Loop { .. } | Operator::If { .. } => {
                            control_depth += 1;
                            if control_depth > MAX_CONTROL_NESTING {
                                return Err(AdmissionError::ControlNestingExceeded {
                                    func_index,
                                    depth: control_depth,
                                });
                            }
                        }
                        Operator::End => {
                            control_depth = control_depth.saturating_sub(1);
                        }
                        _ => {}
                    }
                }

                // Run full wasmparser type/stack validation on this body.
                let mut func_validator = validator
                    .code_section_entry(&body)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?
                    .into_validator(Default::default());
                func_validator
                    .validate(&body)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
            }
            Payload::DataSection(reader) => {
                if memory_count == 0 && reader.count() > 0 {
                    return Err(AdmissionError::InvalidDataSegment {
                        detail: "data segment declared without private memory".into(),
                    });
                }
                validator
                    .data_section(&reader)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                for seg in reader {
                    let seg = seg.map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                    let DataKind::Active {
                        memory_index,
                        offset_expr,
                    } = seg.kind
                    else {
                        return Err(AdmissionError::InvalidDataSegment {
                            detail: "passive data segments are forbidden".into(),
                        });
                    };
                    if memory_index != 0 {
                        return Err(AdmissionError::InvalidDataSegment {
                            detail: format!("data segment targets invalid memory {memory_index}"),
                        });
                    }
                    let mut ops = offset_expr.get_operators_reader();
                    let offset = match ops.read().map_err(|e| AdmissionError::InvalidDataSegment {
                        detail: e.to_string(),
                    })? {
                        Operator::I32Const { value } => value,
                        other => {
                            return Err(AdmissionError::InvalidDataSegment {
                                detail: format!("unsupported data offset operator `{other:?}`"),
                            });
                        }
                    };
                    let end_op = ops.read().map_err(|e| AdmissionError::InvalidDataSegment {
                        detail: e.to_string(),
                    })?;
                    if !matches!(end_op, Operator::End) || !ops.eof() {
                        return Err(AdmissionError::InvalidDataSegment {
                            detail: "data offset must be a single i32.const".into(),
                        });
                    }
                    let Ok(offset_usize) = usize::try_from(offset) else {
                        return Err(AdmissionError::InvalidDataSegment {
                            detail: format!("negative data segment offset {offset}"),
                        });
                    };
                    let Some(end_offset) = offset_usize.checked_add(seg.data.len()) else {
                        return Err(AdmissionError::InvalidDataSegment {
                            detail: "data segment offset overflows".into(),
                        });
                    };
                    if end_offset > MAX_MEMORY_BYTES {
                        return Err(AdmissionError::InvalidDataSegment {
                            detail: format!(
                                "data segment {offset_usize}..{end_offset} exceeds {MAX_MEMORY_BYTES}-byte private memory"
                            ),
                        });
                    }
                    active_data_bytes = active_data_bytes.saturating_add(seg.data.len());
                    if active_data_bytes > MAX_ACTIVE_DATA_BYTES {
                        return Err(AdmissionError::InvalidDataSegment {
                            detail: format!(
                                "aggregate active data bytes {active_data_bytes} exceed {MAX_ACTIVE_DATA_BYTES}"
                            ),
                        });
                    }
                }
            }
            Payload::CustomSection(_) => {
                return Err(AdmissionError::DisallowedSection {
                    section: "custom",
                });
            }
            Payload::End(offset) => {
                validator
                    .end(offset)
                    .map_err(|e| AdmissionError::InvalidBinary {
                        detail: e.to_string(),
                    })?;
                saw_end = true;
            }
            _ => {
                return Err(AdmissionError::DisallowedSection {
                    section: "unknown-or-component",
                });
            }
        }
    }

    if !saw_end {
        return Err(AdmissionError::InvalidBinary {
            detail: "truncated WASM binary (missing end payload)".into(),
        });
    }
    if !found_on_event_export {
        return Err(AdmissionError::InvalidExport {
            detail: format!("missing required function export `{ENTRY_EXPORT}`"),
        });
    }

    Ok(AdmittedModuleInfo {
        module_sha256,
        byte_len: wasm_bytes.len(),
        imported_functions,
        internal_function_count,
        total_operator_count,
        has_private_memory: memory_count == 1,
        active_data_bytes,
    })
}
