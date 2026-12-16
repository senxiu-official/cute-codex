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
