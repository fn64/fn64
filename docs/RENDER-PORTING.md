# Renderer porting conventions

Status: live operating contract referenced from [`AGENTS.md`](../AGENTS.md).

## One vector type per port

A ported struct field, function parameter, or return value that upstream
spells `float3`/`float4` is `fn64_render_ir::Vec3`/`Vec4`
(`crates/fn64-render-ir/src/rsp_math.rs` — `Copy`, `PartialEq`, `Default`,
documented as "a backend-neutral N-component float vector, matching HLSL
`float3`/`float4`"). This holds whether the C++ spelling is `hlslpp::float3`
or `interop::float3`; the two denote the same component set, and a rule
splitting them by namespace was reverse-engineered from a stale conflict, not
decided.

Three exceptions, each for a reason, not a preference:

- **The shared type carries a contract your source does not define.** Prefer
  a local type and say so in Nonclaims. `Mat4` documents `mul` semantics
  (`crates/fn64-render-ir/src/rsp_math.rs`); `interop::float4x4` declares no
  multiplication at all, so `rt64_hlsl_interop.rs`'s `Float4x4` stays local
  and arithmetic-free. Adopting a shared type imports every claim it makes.
- **The value is shader-local, not a ported type.** Loose `float3`/`float4`
  locals inside an HLSL body, and caller-supplied already-sampled values,
  stay bare `[f32; N]` — there is no upstream type to reuse.
- **Independent test oracles.** An oracle written to check a `Vec3` port
  should not be built from `Vec3`; the different shape is what makes it
  independent evidence rather than a transcription of the implementation.

`fn64-render-ir` has no `Vec2` and no 3x3 type. Their absence is not a
license to invent a competing `Float3` — it is why a local `Mat3` or a bare
`[f32; 2]` is correct there. Make no `repr(C)`, size, alignment, or ABI
claim about any of these types when you reuse one; `rt64_hlsl.h` declares an
alignment mismatch across its own HLSL/C++ boundary.
