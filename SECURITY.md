# Security policy

We accept vulnerability reports for **0.1.x** and the **main** branch.

## Report a vulnerability

Use [GitHub Private Vulnerability Reporting](https://github.com/fn64/fn64/security/advisories)
and choose **Report a vulnerability**. If the button is unavailable, open a public issue
asking only for a private security contact. Keep the details private until a maintainer
can coordinate disclosure with you.

Include the version or commit, operating system, impact and steps to reproduce with
synthetic data. Remove personal information, local paths and secrets from logs.
Please leave out ROMs, game assets, saves, private invites and voice recordings.

## Scope

- ROM loading, archive extraction and local file handling
- Parsing and opening `fn64://` and `https://fn64.app/join/` invites
- Room access, message handling and the public relay at `relay.fn64.app`
- Voice chat, including microphone permissions, mute and audio handling
- The optional WebAssembly (WASM) extension host and its permission boundaries

Use your own devices and a local relay for testing. Avoid disrupting public rooms
or accessing other players’ data.
