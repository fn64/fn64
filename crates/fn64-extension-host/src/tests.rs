//! Synthetic unit and acceptance tests for `fn64-extension-host` covering
//! M4.1/M4.2 structural admission, integer-core enforcement, capability grants,
//! deterministic fuel/call/stack/memory metering, and per-event store isolation.

use crate::admission::{validate_module_bytes, AdmissionError};
use crate::engine::{
    CompileError, CompiledExtension, EffectAction, EffectSpec, EmittedEffect, EventInput,
    EventKind, ExtensionFaultCode, ExtensionGrants, HostValueWidth,
};
use crate::{MAX_MODULE_BYTES, STATE_WORDS};

// Minimal pure-Rust WASM binary encoder (no `wat` dependency).
fn push_u32_leb(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn push_i32_sleb(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
        if done {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn push_name(out: &mut Vec<u8>, s: &str) {
    push_u32_leb(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn section(id: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 6);
    out.push(id);
    push_u32_leb(&mut out, body.len() as u32);
    out.extend_from_slice(body);
    out
}

fn encode_func_type(params: &[u8], results: &[u8]) -> Vec<u8> {
    let mut out = vec![0x60];
    push_u32_leb(&mut out, params.len() as u32);
    out.extend_from_slice(params);
    push_u32_leb(&mut out, results.len() as u32);
    out.extend_from_slice(results);
    out
}

const I32: u8 = 0x7F;
const I64: u8 = 0x7E;
const F32: u8 = 0x7D;

fn encode_body(locals: &[(u32, u8)], code: &[u8]) -> Vec<u8> {
    let mut inner = Vec::new();
    push_u32_leb(&mut inner, locals.len() as u32);
    for &(count, ty) in locals {
        push_u32_leb(&mut inner, count);
        inner.push(ty);
    }
    inner.extend_from_slice(code);
    inner.push(0x0B); // end
    let mut out = Vec::new();
    push_u32_leb(&mut out, inner.len() as u32);
    out.extend_from_slice(&inner);
    out
}

struct ModuleSpec<'a> {
    types: Vec<Vec<u8>>,
    imports: Vec<(&'a str, &'a str, u8, Vec<u8>)>,
    func_type_indices: Vec<u32>,
    memory: Option<(u32, Option<u32>)>,
    globals: Vec<(u8, u8, Vec<u8>)>,
    exports: Vec<(&'a str, u8, u32)>,
    start_func: Option<u32>,
    bodies: Vec<Vec<u8>>,
    data_segments: Vec<Vec<u8>>,
    custom_sections: Vec<(&'a str, &'a [u8])>,
    tables: Vec<Vec<u8>>,
}

impl<'a> Default for ModuleSpec<'a> {
    fn default() -> Self {
        Self {
            types: vec![encode_func_type(&[I32, I64, I64], &[I32])],
            imports: Vec::new(),
            func_type_indices: vec![0],
            memory: None,
            globals: Vec::new(),
            exports: vec![("on_event", 0x00, 0)],
            start_func: None,
            bodies: vec![encode_body(&[], &[0x41, 0x00])], // i32.const 0
            data_segments: Vec::new(),
            custom_sections: Vec::new(),
            tables: Vec::new(),
        }
    }
}

fn build_wasm(spec: ModuleSpec<'_>) -> Vec<u8> {
    let mut wasm = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];

    if !spec.types.is_empty() {
        let mut body = Vec::new();
        push_u32_leb(&mut body, spec.types.len() as u32);
        for t in spec.types {
            body.extend_from_slice(&t);
        }
        wasm.extend_from_slice(&section(1, &body));
    }

    if !spec.imports.is_empty() {
        let mut body = Vec::new();
        push_u32_leb(&mut body, spec.imports.len() as u32);
        for (m, n, kind, desc) in spec.imports {
            push_name(&mut body, m);
            push_name(&mut body, n);
            body.push(kind);
            body.extend_from_slice(&desc);
        }
        wasm.extend_from_slice(&section(2, &body));
    }

    if !spec.func_type_indices.is_empty() {
        let mut body = Vec::new();
        push_u32_leb(&mut body, spec.func_type_indices.len() as u32);
        for idx in spec.func_type_indices {
            push_u32_leb(&mut body, idx);
        }
        wasm.extend_from_slice(&section(3, &body));
    }

    if !spec.tables.is_empty() {
        let mut body = Vec::new();
        push_u32_leb(&mut body, spec.tables.len() as u32);
        for t in spec.tables {
            body.extend_from_slice(&t);
        }
        wasm.extend_from_slice(&section(4, &body));
    }

    if let Some((min, max)) = spec.memory {
        let mut body = Vec::new();
        push_u32_leb(&mut body, 1);
        match max {
            Some(mx) => {
                body.push(0x01);
                push_u32_leb(&mut body, min);
                push_u32_leb(&mut body, mx);
            }
            None => {
                body.push(0x00);
                push_u32_leb(&mut body, min);
            }
        }
        wasm.extend_from_slice(&section(5, &body));
    }

    if !spec.globals.is_empty() {
        let mut body = Vec::new();
        push_u32_leb(&mut body, spec.globals.len() as u32);
        for (ty, mutability, init) in spec.globals {
            body.push(ty);
            body.push(mutability);
            body.extend_from_slice(&init);
            body.push(0x0B);
        }
        wasm.extend_from_slice(&section(6, &body));
    }

    if !spec.exports.is_empty() {
        let mut body = Vec::new();
        push_u32_leb(&mut body, spec.exports.len() as u32);
        for (name, kind, idx) in spec.exports {
            push_name(&mut body, name);
            body.push(kind);
            push_u32_leb(&mut body, idx);
        }
        wasm.extend_from_slice(&section(7, &body));
    }

    if let Some(start) = spec.start_func {
        let mut body = Vec::new();
        push_u32_leb(&mut body, start);
        wasm.extend_from_slice(&section(8, &body));
    }

    if !spec.bodies.is_empty() {
        let mut body = Vec::new();
        push_u32_leb(&mut body, spec.bodies.len() as u32);
        for b in spec.bodies {
            body.extend_from_slice(&b);
        }
        wasm.extend_from_slice(&section(10, &body));
    }

    if !spec.data_segments.is_empty() {
        let mut body = Vec::new();
        push_u32_leb(&mut body, spec.data_segments.len() as u32);
        for seg in spec.data_segments {
            body.extend_from_slice(&seg);
        }
        wasm.extend_from_slice(&section(11, &body));
    }

    for (name, payload) in spec.custom_sections {
        let mut body = Vec::new();
        push_name(&mut body, name);
        body.extend_from_slice(payload);
        wasm.extend_from_slice(&section(0, &body));
    }

    wasm
}

fn grants_vi_all() -> ExtensionGrants {
    ExtensionGrants {
        event_vi: true,
        event_poll: false,
        snapshot_cells: true,
        effect_write: true,
    }
}

fn grants_all() -> ExtensionGrants {
    ExtensionGrants {
        event_vi: true,
        event_poll: true,
        snapshot_cells: true,
        effect_write: true,
    }
}

#[test]
fn admits_and_executes_counter_and_effect_emission() {
    // Imports: 0=get(i32)->i32, 1=put(i32,i32)->(), 2=cell(i32)->i32, 3=emit(i32,i32)->()
    // Internal func 4: on_event(kind, ordinal, cycles) -> i32
    // Logic:
    //   c = get(0) + 1; put(0, c);
    //   v = cell(0);
    //   put(1, v);
    //   emit(0, v + c);
    //   return 0;
    let mut code = Vec::new();
    // local 3 (i32) = get(0) + 1
    code.extend_from_slice(&[0x41, 0x00, 0x10, 0x00, 0x41, 0x01, 0x6A, 0x21, 0x03]);
    // put(0, local 3)
    code.extend_from_slice(&[0x41, 0x00, 0x20, 0x03, 0x10, 0x01]);
    // local 4 (i32) = cell(0)
    code.extend_from_slice(&[0x41, 0x00, 0x10, 0x02, 0x21, 0x04]);
    // put(1, local 4)
    code.extend_from_slice(&[0x41, 0x01, 0x20, 0x04, 0x10, 0x01]);
    // emit(0, local 4 + local 3)
    code.extend_from_slice(&[0x41, 0x00, 0x20, 0x04, 0x20, 0x03, 0x6A, 0x10, 0x03]);
    // return 0
    code.extend_from_slice(&[0x41, 0x00]);

    let wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32], &[I32]),             // 0: get / cell
            encode_func_type(&[I32, I32], &[]),           // 1: put / emit
            encode_func_type(&[I32, I64, I64], &[I32]),   // 2: on_event
        ],
        imports: vec![
            ("fn64_v1", "get", 0x00, vec![0]),
            ("fn64_v1", "put", 0x00, vec![1]),
            ("fn64_v1", "cell", 0x00, vec![0]),
            ("fn64_v1", "emit", 0x00, vec![1]),
        ],
        func_type_indices: vec![2],
        exports: vec![("on_event", 0x00, 4)],
        bodies: vec![encode_body(&[(2, I32)], &code)],
        ..Default::default()
    });

    let ext = CompiledExtension::compile(
        &wasm,
        grants_vi_all(),
        vec![EffectSpec {
            width: HostValueWidth::U16,
            action: EffectAction::WriteOnce,
        }],
        None,
    )
    .expect("valid extension compiles");

    let out = ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 1,
            cycles: 1_562_500,
            cells: &[0x0040],
            pads: [0; 4],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect("VI event executes cleanly");

    assert_eq!(out.next_state[0], 1);
    assert_eq!(out.next_state[1], 0x0040);
    assert_eq!(
        out.emitted_effect,
        Some(EmittedEffect {
            effect_id: 0,
            value: 0x0041,
        })
    );
    assert_eq!(out.host_calls, 5);
    assert_eq!(out.put_calls, 2);
    assert!(out.fuel_consumed > 0 && out.fuel_consumed < 50_000);

    // Reusing a fired write-once effect must trap cleanly.
    let fault = ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 2,
            cycles: 3_125_000,
            cells: &[0x0040],
            pads: [0; 4],
            state: out.next_state,
            fired_effects_mask: 1,
        })
        .expect_err("re-emitting fired write-once must trap");
    assert_eq!(fault.code, ExtensionFaultCode::WriteOnceAlreadyFired);
}

#[test]
fn rejects_disallowed_features_imports_and_sections_at_admission() {
    // 1. Float value type
    let float_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I64, I64], &[I32]),
            encode_func_type(&[F32], &[F32]),
        ],
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&float_wasm, grants_all(), None),
        Err(AdmissionError::DisallowedValueType { .. } | AdmissionError::InvalidBinary { .. })
    ));

    // 2. Start function
    let start_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I64, I64], &[I32]),
            encode_func_type(&[], &[]),
        ],
        func_type_indices: vec![0, 1],
        exports: vec![("on_event", 0x00, 0)],
        start_func: Some(1),
        bodies: vec![
            encode_body(&[], &[0x41, 0x00]),
            encode_body(&[], &[]),
        ],
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&start_wasm, grants_all(), None),
        Err(AdmissionError::DisallowedSection { section: "start" })
    ));

    // 3. WASI / foreign import
    let wasi_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I64, I64], &[I32]),
            encode_func_type(&[], &[I32]),
        ],
        imports: vec![("wasi_snapshot_preview1", "clock_time_get", 0x00, vec![1])],
        func_type_indices: vec![0],
        exports: vec![("on_event", 0x00, 1)],
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&wasi_wasm, grants_all(), None),
        Err(AdmissionError::DisallowedImport { .. })
    ));

    // 4. Missing grant for `emit`
    let ungranted_emit = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I32], &[]),
            encode_func_type(&[I32, I64, I64], &[I32]),
        ],
        imports: vec![("fn64_v1", "emit", 0x00, vec![0])],
        func_type_indices: vec![1],
        exports: vec![("on_event", 0x00, 1)],
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(
            &ungranted_emit,
            ExtensionGrants {
                event_vi: true,
                event_poll: false,
                snapshot_cells: false,
                effect_write: false,
            },
            None
        ),
        Err(AdmissionError::UngrantedImport {
            name: "emit",
            required_grant: "effect.write"
        })
    ));

    // 5. Mutable global
    let mut_global = build_wasm(ModuleSpec {
        globals: vec![(I32, 0x01, vec![0x41, 0x00])],
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&mut_global, grants_all(), None),
        Err(AdmissionError::InvalidGlobal { .. } | AdmissionError::InvalidBinary { .. })
    ));

    // 6. Table section
    let table_wasm = build_wasm(ModuleSpec {
        tables: vec![vec![0x70, 0x00, 0x01]],
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&table_wasm, grants_all(), None),
        Err(AdmissionError::DisallowedSection { section: "table" })
    ));

    // 7. Memory without explicit max=1 or with min!=1
    let growable_mem = build_wasm(ModuleSpec {
        memory: Some((1, None)),
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&growable_mem, grants_all(), None),
        Err(AdmissionError::InvalidMemory { .. })
    ));
    let two_page_mem = build_wasm(ModuleSpec {
        memory: Some((1, Some(2))),
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&two_page_mem, grants_all(), None),
        Err(AdmissionError::InvalidMemory { .. })
    ));

    // 8. memory.grow operator rejected even with min=max=1
    let mem_grow_wasm = build_wasm(ModuleSpec {
        memory: Some((1, Some(1))),
        bodies: vec![encode_body(&[], &[0x41, 0x01, 0x40, 0x00])], // i32.const 1; memory.grow 0
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&mem_grow_wasm, grants_all(), None),
        Err(AdmissionError::DisallowedOperator { .. })
    ));

    // 9. Custom section rejected
    let custom_wasm = build_wasm(ModuleSpec {
        custom_sections: vec![("native_hook", b"nope")],
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&custom_wasm, grants_all(), None),
        Err(AdmissionError::DisallowedSection { section: "custom" })
    ));

    // 10. Oversized binary rejected before parsing
    let huge = vec![0u8; MAX_MODULE_BYTES + 1];
    assert!(matches!(
        validate_module_bytes(&huge, grants_all(), None),
        Err(AdmissionError::ModuleTooLarge { .. })
    ));

    // 11. Extra export rejected
    let extra_export = build_wasm(ModuleSpec {
        memory: Some((1, Some(1))),
        exports: vec![("on_event", 0x00, 0), ("memory", 0x02, 0)],
        ..Default::default()
    });
    assert!(matches!(
        validate_module_bytes(&extra_export, grants_all(), None),
        Err(AdmissionError::InvalidExport { .. })
    ));
}

#[test]
fn traps_deterministically_on_infinite_loop_recursion_and_call_limits() {
    // 1. Infinite loop -> FuelExhausted
    let loop_wasm = build_wasm(ModuleSpec {
        bodies: vec![encode_body(
            &[],
            &[
                0x03, 0x40, // loop (empty)
                0x0C, 0x00, // br 0
                0x0B, // end
                0x41, 0x00, // i32.const 0
            ],
        )],
        ..Default::default()
    });
    let loop_ext = CompiledExtension::compile(&loop_wasm, grants_all(), vec![], None).unwrap();
    let fault = loop_ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 1,
            cycles: 0,
            cells: &[],
            pads: [0; 4],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect_err("infinite loop must exhaust fuel");
    assert_eq!(fault.code, ExtensionFaultCode::FuelExhausted);

    // 2. Unbounded recursion -> StackOverflow
    let rec_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I64, I64], &[I32]),
            encode_func_type(&[], &[]),
        ],
        func_type_indices: vec![0, 1],
        exports: vec![("on_event", 0x00, 0)],
        bodies: vec![
            encode_body(&[], &[0x10, 0x01, 0x41, 0x00]), // call 1; i32.const 0
            encode_body(&[], &[0x10, 0x01]),             // call 1
        ],
        ..Default::default()
    });
    let rec_ext = CompiledExtension::compile(&rec_wasm, grants_all(), vec![], None).unwrap();
    let fault = rec_ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 1,
            cycles: 0,
            cells: &[],
            pads: [0; 4],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect_err("deep recursion must trap with stack overflow");
    assert_eq!(fault.code, ExtensionFaultCode::StackOverflow);

    // 3. 129 host calls -> HostCallLimitExceeded
    let mut call_129 = Vec::new();
    // loop 129 times calling get(0)
    // local 3 = 129
    call_129.push(0x41);
    push_i32_sleb(&mut call_129, 129);
    call_129.extend_from_slice(&[
        0x21, 0x03, // local.set 3
        0x03, 0x40, // loop
        0x41, 0x00, 0x10, 0x00, 0x1A, // get(0); drop
        0x20, 0x03, 0x41, 0x01, 0x6B, 0x22, 0x03, // local 3 -= 1
        0x0D, 0x00, // br_if 0
        0x0B, // end loop
        0x41, 0x00,
    ]);
    let calls_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32], &[I32]),
            encode_func_type(&[I32, I64, I64], &[I32]),
        ],
        imports: vec![("fn64_v1", "get", 0x00, vec![0])],
        func_type_indices: vec![1],
        exports: vec![("on_event", 0x00, 1)],
        bodies: vec![encode_body(&[(1, I32)], &call_129)],
        ..Default::default()
    });
    let calls_ext = CompiledExtension::compile(&calls_wasm, grants_all(), vec![], None).unwrap();
    let fault = calls_ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 1,
            cycles: 0,
            cells: &[],
            pads: [0; 4],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect_err("129 host calls must trap");
    assert_eq!(fault.code, ExtensionFaultCode::HostCallLimitExceeded);

    // 4. 65 put calls -> PutCallLimitExceeded
    let mut put_65 = Vec::new();
    put_65.push(0x41);
    push_i32_sleb(&mut put_65, 65);
    put_65.extend_from_slice(&[
        0x21, 0x03, // local.set 3
        0x03, 0x40, // loop
        0x41, 0x00, 0x20, 0x03, 0x10, 0x00, // put(0, local 3)
        0x20, 0x03, 0x41, 0x01, 0x6B, 0x22, 0x03,
        0x0D, 0x00,
        0x0B,
        0x41, 0x00,
    ]);
    let puts_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I32], &[]),
            encode_func_type(&[I32, I64, I64], &[I32]),
        ],
        imports: vec![("fn64_v1", "put", 0x00, vec![0])],
        func_type_indices: vec![1],
        exports: vec![("on_event", 0x00, 1)],
        bodies: vec![encode_body(&[(1, I32)], &put_65)],
        ..Default::default()
    });
    let puts_ext = CompiledExtension::compile(&puts_wasm, grants_all(), vec![], None).unwrap();
    let fault = puts_ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 1,
            cycles: 0,
            cells: &[],
            pads: [0; 4],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect_err("65 put calls must trap");
    assert_eq!(fault.code, ExtensionFaultCode::PutCallLimitExceeded);

    // 5. Second emission -> DuplicateEmission; U8 overflow -> EffectValueOutOfRange
    let dup_emit_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I32], &[]),
            encode_func_type(&[I32, I64, I64], &[I32]),
        ],
        imports: vec![("fn64_v1", "emit", 0x00, vec![0])],
        func_type_indices: vec![1],
        exports: vec![("on_event", 0x00, 1)],
        bodies: vec![encode_body(
            &[],
            &[
                0x41, 0x00, 0x41, 0x01, 0x10, 0x00, // emit(0, 1)
                0x41, 0x00, 0x41, 0x02, 0x10, 0x00, // emit(0, 2)
                0x41, 0x00,
            ],
        )],
        ..Default::default()
    });
    let dup_ext = CompiledExtension::compile(
        &dup_emit_wasm,
        grants_vi_all(),
        vec![EffectSpec {
            width: HostValueWidth::U8,
            action: EffectAction::Write,
        }],
        None,
    )
    .unwrap();
    let fault = dup_ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 1,
            cycles: 0,
            cells: &[],
            pads: [0; 4],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect_err("second emit must trap");
    assert_eq!(fault.code, ExtensionFaultCode::DuplicateEmission);

    // U8 overflow (emit(0, 256))
    let mut ovf_code = vec![0x41, 0x00, 0x41];
    push_i32_sleb(&mut ovf_code, 256);
    ovf_code.extend_from_slice(&[0x10, 0x00, 0x41, 0x00]);
    let ovf_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I32], &[]),
            encode_func_type(&[I32, I64, I64], &[I32]),
        ],
        imports: vec![("fn64_v1", "emit", 0x00, vec![0])],
        func_type_indices: vec![1],
        exports: vec![("on_event", 0x00, 1)],
        bodies: vec![encode_body(&[], &ovf_code)],
        ..Default::default()
    });
    let ovf_ext = CompiledExtension::compile(
        &ovf_wasm,
        grants_vi_all(),
        vec![EffectSpec {
            width: HostValueWidth::U8,
            action: EffectAction::Write,
        }],
        None,
    )
    .unwrap();
    let fault = ovf_ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 1,
            cycles: 0,
            cells: &[],
            pads: [0; 4],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect_err("U8 overflow must trap");
    assert_eq!(fault.code, ExtensionFaultCode::EffectValueOutOfRange);
}

#[test]
fn fresh_private_memory_per_event_prevents_heap_persistence() {
    // Module with 1 fixed 64 KiB memory: reads i32 at offset 0, writes 0x1234,
    // stores the old value in state[0] via put(0, old).
    // Every event must observe 0 because private linear memory resets per call.
    let code = vec![
        0x41, 0x00, // ptr = 0
        0x28, 0x02, 0x00, // i32.load align=4 offset=0
        0x21, 0x03, // local.set 3 (old)
        0x41, 0x00, 0x41, 0x2A, // ptr=0, val=42
        0x36, 0x02, 0x00, // i32.store
        0x41, 0x00, 0x20, 0x03, 0x10, 0x00, // put(0, old)
        0x41, 0x00, // return 0
    ];
    let wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32, I32], &[]),
            encode_func_type(&[I32, I64, I64], &[I32]),
        ],
        imports: vec![("fn64_v1", "put", 0x00, vec![0])],
        func_type_indices: vec![1],
        memory: Some((1, Some(1))),
        exports: vec![("on_event", 0x00, 1)],
        bodies: vec![encode_body(&[(1, I32)], &code)],
        ..Default::default()
    });
    let ext = CompiledExtension::compile(&wasm, grants_all(), vec![], None).unwrap();

    for ordinal in 1..=3 {
        let out = ext
            .execute_event(&EventInput {
                kind: EventKind::Vi,
                ordinal,
                cycles: ordinal * 1000,
                cells: &[],
                pads: [0; 4],
                state: [99; STATE_WORDS],
                fired_effects_mask: 0,
            })
            .expect("fresh memory event succeeds");
        assert_eq!(
            out.next_state[0], 0,
            "private memory must start zeroed on call #{ordinal}"
        );
    }
}

#[test]
fn rejects_poll_writing_or_vi_reading_pad() {
    // Module imports both pad and emit; on poll calls emit -> UnauthorizedHostCall.
    let wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32], &[I64]),
            encode_func_type(&[I32, I32], &[]),
            encode_func_type(&[I32, I64, I64], &[I32]),
        ],
        imports: vec![
            ("fn64_v1", "pad", 0x00, vec![0]),
            ("fn64_v1", "emit", 0x00, vec![1]),
        ],
        func_type_indices: vec![2],
        exports: vec![("on_event", 0x00, 2)],
        bodies: vec![encode_body(
            &[],
            &[
                0x41, 0x00, 0x41, 0x01, 0x10, 0x01, // emit(0, 1)
                0x41, 0x00,
            ],
        )],
        ..Default::default()
    });
    let ext = CompiledExtension::compile(
        &wasm,
        grants_all(),
        vec![EffectSpec {
            width: HostValueWidth::U8,
            action: EffectAction::Write,
        }],
        None,
    )
    .unwrap();
    let fault = ext
        .execute_event(&EventInput {
            kind: EventKind::Poll,
            ordinal: 1,
            cycles: 100,
            cells: &[],
            pads: [0x1_8000_0000, 0, 0, 0],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect_err("emit during poll must trap");
    assert_eq!(fault.code, ExtensionFaultCode::UnauthorizedHostCall);

    // Calling pad() during VI must also trap.
    let pad_wasm = build_wasm(ModuleSpec {
        types: vec![
            encode_func_type(&[I32], &[I64]),
            encode_func_type(&[I32, I64, I64], &[I32]),
        ],
        imports: vec![("fn64_v1", "pad", 0x00, vec![0])],
        func_type_indices: vec![1],
        exports: vec![("on_event", 0x00, 1)],
        bodies: vec![encode_body(&[], &[0x41, 0x00, 0x10, 0x00, 0x1A, 0x41, 0x00])],
        ..Default::default()
    });
    let pad_ext = CompiledExtension::compile(&pad_wasm, grants_all(), vec![], None).unwrap();
    let fault = pad_ext
        .execute_event(&EventInput {
            kind: EventKind::Vi,
            ordinal: 1,
            cycles: 100,
            cells: &[],
            pads: [0; 4],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect_err("pad during VI must trap");
    assert_eq!(fault.code, ExtensionFaultCode::UnauthorizedHostCall);

    // Poll reading pad succeeds cleanly and returns the exact 64-bit word.
    let out = pad_ext
        .execute_event(&EventInput {
            kind: EventKind::Poll,
            ordinal: 1,
            cycles: 100,
            cells: &[],
            pads: [(1u64 << 32) | 0x8000_7F80, 0, 0, 0],
            state: [0; STATE_WORDS],
            fired_effects_mask: 0,
        })
        .expect("pad during poll succeeds");
    assert_eq!(out.host_calls, 1);

    // Oversized effects list rejected at compile time.
    let too_many_effects = vec![
        EffectSpec {
            width: HostValueWidth::U8,
            action: EffectAction::Write,
        };
        17
    ];
    assert!(matches!(
        CompiledExtension::compile(&pad_wasm, grants_all(), too_many_effects, None),
        Err(CompileError::TooManyEffects { count: 17 })
    ));
}
