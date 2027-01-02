mod tests {
    use fn64_abi::save_state::{session_state_shape, FORMAT_VERSION};
    use sha2::{Digest, Sha256};

    /// The versions since shapes are pinned, with the first bytes of the SHA-256
    /// of each. Append to it: an entry that changes is a version with two
    /// encodings.
    const SHAPES: [(u32, &str); 13] = [
        (13, "04eefa8e3c4d748e80fd36ef2a25b448"),
        (14, "9b472917790bd23bafceb9e2a2d97237"),
        (15, "b3b32e1e1cbb99a4fd4c68b4687f9d19"),
        (16, "706fe8b75cebfc1bc35953d63569a66b"),
        (17, "bc5b055c0820277f940e101448ba416d"),
        (18, "a0b84566cf5c9eb86e4c24054e11c4d8"),
        (19, "5916be1e8984f637541729f164667b97"),
        (20, "13e52f3a7c443490d774dca091a33f4f"),
        (21, "f7ba80cc7f244716f14b0458f47f6278"),
        (22, "2d83e0b9469a5ff350320aaf163ea84a"),
        (23, "3e5ec22b70584d1aa1f2ba27fa118a51"),
        (24, "e1fdb1b5880d8acb251befdc53438580"),
        (25, "761b93b7bebd94d06ffc29cfa5a6eb76"),
    ];

    #[test]
    fn the_format_version_names_one_encoding() {
        assert!(
            SHAPES.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "a version is listed once"
        );
        let shape = format!(
            "{}\nrenderer:{}",
            session_state_shape(),
            fn64_render_wgpu::renderer_state_shape(),
        );
        let digest: String = Sha256::digest(&shape)
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            SHAPES.last(),
            Some(&(FORMAT_VERSION, digest.as_str())),
            "the encoding of a saved type changed. Raise FORMAT_VERSION and append the new pair. \
             The encoding is now:\n{shape}"
        );
    }
}
