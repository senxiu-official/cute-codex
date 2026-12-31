## 0.177.3-r86 "Everflow"

- When the host switches a stored thread to another endpoint of the same service and records the switch boundary, the thread continues from its visible conversation, while the original history stays available.
- Child threads recover their history and parent correctly after such a switch, including child threads created by older versions.
- When the host negotiates `cutexMemoryWriteV1`, patches that edit project memory files are reported to it so it can keep their version history; while the host is restoring project memory such a patch waits up to 130 seconds and is then refused, not queued.
- When the host enables per-profile installation IDs, each selected profile keeps its own ID beside its credentials, and analytics, feedback, update checks and metrics export are off.
- Realtime sessions can opt out of recording live captions: with `disableTranscriptHistory`, captions are still delivered live but are not written to thread history, turn input or mode instructions, and inbound realtime delegation is ignored as well.
- Realtime sessions can set `disableTurnHandoffs` to ignore inbound realtime delegation while transcripts keep arriving.
- Both realtime options belong to `thread/realtime/start`, which is an experimental API: clients must opt in with the `experimentalApi` capability.

## 0.177.3-r79 "Beautiful World"

- Reduces repeated instructions when resuming a thread or switching models. Prompt cleanup preserves workspace permissions and approval requirements.
- Keeps stable request prefixes across turns to improve cache reuse. Local request diagnostics use fingerprints to compare changes.
- Fixes working directory handling for command execution. A malformed user rule file still permits conversation, while affected operations wait for a valid policy.
- Corrects recovery of child threads and tool metadata on resume.

### Known test limitations

Three Linux concurrent network approval tests can time out while awaiting a second model request. The same timeouts occurred on upstream 0.177.3. For standalone codex-prompts tests, enable the workspace feature set to include the futures features required by codex-git-utils.

### Other changes

- cute-codex: under the unelevated (restricted-token) Windows sandbox, a shell command whose PowerShell is the Microsoft Store build (`C:\Program Files\WindowsApps\Microsoft.PowerShell_*\pwsh.exe` or its `WindowsApps\pwsh.exe` alias) failed to start (`CreateProcessAsUserW` access denied, tool `exit -1`). It now gets the same unpackaged fallback as the elevated and MXC backends (an installed `pwsh.exe`, else Windows PowerShell); without a sandbox the user's PATH choice is unchanged.
- Fix missing command lifecycle events when unified exec cannot create a process, preserving approval rejection and sandbox retry behavior. Thanks @Marvinthebored ([#44557](https://github.com/openai/codex/issues/44557)).
