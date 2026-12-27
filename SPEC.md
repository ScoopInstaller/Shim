# Scoop Shim

<table>
<tbody>
  <tr><td><b>Status</b></td><td>Normative</td></tr>
  <tr><td><b>Authors</b></td><td>Hsiao-nan Cheung (@niheaven), Chawye Hsu (@chawyehsu)</td></tr>
  <tr><td><b>Spec-Version</b></td><td>1.3</td></tr>
  <tr><td><b>Created</b></td><td>Nov 9, 2026</td></tr>
  <tr><td><b>Updated</b></td><td>Dec 28, 2026</td></tr>
</tbody>
</table>

## Abstract

This document describes and standardizes Scoop Shim, a key subsystem of Scoop, a command-line installer for Windows.

## Motivation

As Scoop has continued to evolve, the approach to shims has progressed from the initial `.ps1` PowerShell script-based shims to C#-based binary shims, and subsequently to support for shims developed in a variety of programming languages and even external implementations.

The shift from a single owned implementation to multiple implementations increases complexity of the system, necessitating consensus.

This document aims to describe and standardize the system through a formal, language-agnostic protocol, thereby enabling consistently observable behavior and interoperability across different implementations.

## Editorial guidelines

### Style

This specification follows a consistent style for headings, lists. All headings are title-case capitalized. Lists use `-` for unordered items.

### Versioning

This document has versioning semantics. **Spec-Version** is a `MAJOR.MINOR` version indicating the current active version of the specification. A major version bump indicates an incompatible change, while a minor version bump indicates an additive change. Editorial changes do not change the version of the specification.

### Workflow

The editorial workflow for this document involves proposing changes, discussing them, reaching consensus among the authors and stakeholders, and finalizing them. Changes that affect the normative behavior require careful consideration and may trigger a version bump according to the rules outlined in the Versioning section.

When a nascent idea emerges, initiate a discussion by opening a new GitHub issue. As the idea matures, submit a pull request proposing the changes, which will then undergo stakeholder review and further refinement. Once merged, the proposal moves into the implementation phase.

## Specification

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "NOT RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in BCP 14 [RFC2119] [RFC8174] when, and only when, they appear in all capitals, as shown here.

### Glossary

- **Shim:** A binary executable that acts as a launcher for another executable, reads and behaves according to its paired shim configuration data.
- **Shim name:** The base name of the shim, that is, the filename with the executable extension removed if present.
- **Shim configuration data:** The structured information that describes how the shim should behave, stored in a configuration file beside the shim.
- **Pair:** The relationship between a shim and its corresponding configuration data. A shim named `name` and its paired `<name>.shim` file together constitute a pair.
- **Shim Provisioner:** The component or utility responsible for generating, updating, and removing shims and their paired configuration data.
- **Shim Inspector:** The component or utility responsible for querying and validating shims and their paired configuration data without modifying them.
- **Shim Orchestrator:** The component or utility containing both the Shim Provisioner and the Shim Inspector, responsible for the full lifecycle and governance of shims, including creation, configuration, inspection and deletion of shims and their paired configuration data. For example, Scoop (or its shim subsystem) acts as the Shim Orchestrator.
- **Field:** A key-value pair in the shim configuration data.
- **Implementation:** The specific details of how a shim is realized in code, including its internal logic, data structures, and interactions with the operating system.

### 1. Scope

This specification defines standardized observable behaviors of a shim, it does not define:

- How or when Scoop or Shim orchestrators generate or manage shims;
- an implementation language, build system, binary size, or source layout;
- behavior in response to fields not defined in this specification;
- the exact wording of diagnostics.

### 2. Required behaviors

The behaviors described in this section are mandatory for any shim implementation that claims compliance with this specification.

#### 2.1 Identity and pairing

A shim reads its configuration data from the paired `.shim` file:

- determine its own **shim name**;
- append `.shim` to the shim name to form the paired configuration file name.

If the paired `.shim` does not exist, the shim MUST report a diagnostic to stderr and terminate with exit code 1. Any other open or read failure MUST also be reported and exit 1.

The canonical tool executable is `shim.exe`; only this name reserves arguments (§2.6). A shim renamed to `<command>.exe` passes every argument to the target.

#### 2.2 File encoding and syntax

The `.shim` configuration file MUST be saved and read as UTF-8, with or without a UTF-8 BOM. ASCII is valid UTF-8. Line endings SHALL be LF or CRLF.

Each line is one of:

- **blank**: only whitespace;
- **comment**: the first non-whitespace characters are `#`, `;`, or `//`;
- **field**: `key = value`, where the separator is the first `=`; the key is trimmed of surrounding whitespace and the value of leading whitespace; the line is right-trimmed before it is split, so a value cannot end in whitespace.
- **malformed**: anything else.

Whitespace for these rules is the Unicode `White_Space` set, not a locale-dependent whitespace table.

Blank and comment lines are ignored.

A field line with no key (`= value`) is also malformed. Any malformed line is fatal: the shim MUST report it and terminate with exit code 1.

A non-fatal line error: invalid UTF-8, a bare `env:`/`env?:`/`env!:` when the feature is advertised, or a platform-rejected variable, MUST be reported and that line skipped; the rest of the configuration file reads and the shim continues to behave.

Field keys are matched ASCII case-insensitively.

#### 2.3 Required fields

The fields defined below are required to have support in a shim implementation.

##### `path`

`path` is required and names the target executable.

- Wrapping double quotes are stripped after expansion.
- A value beginning with `\` or `/` MUST be rejected.
- A value whose first two characters are an ASCII drive letter and `:` is passed to the platform as written.
- A relative value that contains a separator is resolved against the shim's current directory; that absolute path is launched.
- A bare name, a relative value with no separator, is resolved by the shim, and the first match is launched:
  1. the shim's current directory, unless `NoDefaultCurrentDirectoryInExePath` is set to a non-empty value;
  2. each `PATH` directory, in order; empty entries are skipped and one pair of wrapping quotes is stripped.
  Within a directory, `<name>.com` is tried before `<name>.exe`; a name whose final component contains a dot is tried as written. Only an existing file matches.
  Both variables are read as the shim was started: `env:` overrides (§3.2) shape the target's environment, not this search.
- The system and Windows directories, `PATHEXT`, and the shim's own directory are not searched. A bare name that is not found MUST be reported and exit 1; the shim MUST NOT fall back to a wider search.
- An empty `path` is equivalent to a missing `path`.
- Repeated `path` keys take their last value.

A `.shim` file with no `path` MUST be rejected with a diagnostic and exit 1.

##### `args`

A shim MUST support `args`. The field is optional in the file.

- Repeated `args` keys append in file order.
- The value is parsed with Windows command-line rules: quotes group arguments, and the backslash-before-quote rules apply.
- The caller's arguments are appended after the `args` values.
- `%VAR%` is not expanded in `args`; the child sees what it would have received from a direct command line.
- An empty `args` value contributes nothing.

#### 2.4 Launch and exit

The shim MUST:

- launch the target named by `path`;
- append the caller's arguments after the `args` values, re-quoted according to Windows command-line rules;
- wait for the target to exit;
- exit with the target's exit code unchanged, including values above 255 and NTSTATUS crash codes;
- use exit 1 only for an internal failure.

On a successful launch the shim MUST NOT write to stdout or stderr.

The shim SHOULD keep the direct child within its lifetime where the platform allows; a child's deliberate detach and its descendants are out of scope. If the platform refuses that tie, the shim MAY run ungoverned but SHOULD report the failure.

The shim SHOULD be able to handle paths longer than `MAX_PATH` where the platform permits.

The shim MUST NOT terminate on a console control event that the child is meant to handle.

#### 2.5 Errors and exit codes

Diagnostics MUST go to stderr. A missing or malformed `.shim` and an internal failure exit 1; a non-fatal line error is reported and skipped. The target's exit code is forwarded exactly, and a successful launch produces no shim output. Diagnostic wording is not normative.

#### 2.6 Self-description

The canonical `shim.exe` MUST implement self-description for the unpaired case.

The shim enters self-description mode only when all of the following hold:

- the executable's shim name is `shim`, compared ASCII case-insensitively;
- no user argument is present, or exactly one user argument is present and it is `--version` or `-v`, compared case-sensitively;
- the paired `shim.shim` does not exist.

In that mode the shim MUST write exactly two ASCII lines to stdout and exit 0:

```text
shim <version> (<impl>)
Features: [<feature> ...]
```

- `<version>` matches `N[.N[.N[.N]]]` and MUST NOT carry a `v` prefix.
- `<impl>` matches `[a-z0-9-]+` and identifies the implementation. It does not participate in feature detection.
- The `Features:` line is defined in §4. The square brackets in the code block denote optional repetition, not literal characters.
- There is exactly one space after `shim`, one before `(`, and one after `Features:` if a token follows.
- There is no trailing whitespace.
- The line ending is LF.
- The exit code is 0.

If `shim.shim` exists or the shim name is not `shim`, normal shim behavior applies. If the paired file is missing but the argument is not one of the accepted forms, normal behavior applies and reports the missing file. If the paired file exists but cannot be read, normal error handling applies; the shim MUST NOT print self-description.

### 3. Optional features

A shim MAY implement any subset of the features in this part. It MUST advertise exactly the set it implements in `Features:` (§4). A shim provisioner MUST NOT emit syntax for a feature the target shim does not advertise.

For `cwd` and environment values, `%VAR%` and `%~dp0` expand only when `expand` and `dp0` are advertised; otherwise they are literal.

#### 3.1 `cwd`

**Token:** `cwd`

**Fields:** `cwd`, `workdir` (ASCII case-insensitive; the last value wins).

The value sets the target's working directory. Wrapping double quotes are stripped. A relative value is resolved by the platform against the shim's current directory. The shim does not create the directory.

#### 3.2 `env`

**Token:** `env`

**Fields:** any key that is not one of `path`, `args`, `cwd`, `workdir`, `elevate`, `runas`, and is not prefixed with `env!:`. An optional `env:` or `env?:` prefix is matched ASCII case-insensitively and stripped; the remainder is the variable name.

The key names an environment variable and the value is its default. A default is applied only when the variable has no value at the time the line is applied. An external value or an earlier assignment counts; an absent or empty value counts as unset. Wrapping double quotes are stripped. A bare `env:` or `env?:` names no variable: it MUST be reported and skipped.

Environment assignments are applied in file order; a later line observes the value set by an earlier line.

##### 3.2.1 `env-force`

**Token:** `env-force`

**Fields:** `env!:NAME` (prefix matched ASCII case-insensitively; the remainder is the variable name verbatim).

A force line always sets `NAME`, including an empty value. Wrapping double quotes are stripped and `expand`/`dp0` apply as in `env`. A bare `env!:` names no variable: it MUST be reported and skipped.

`PATH` normally has a value; use `env!:PATH` to replace or extend it. `env:PATH` is a default and normally does not apply.

#### 3.3 `elevate`

**Token:** `elevate`

**Fields:** `elevate`, `runas` (ASCII case-insensitive; the last value wins).

The value requests UAC elevation for the target. The ASCII case-insensitive values `true`, `1`, and `yes` are true; every other value is false.

An elevated launch goes through the platform's elevation API and may not establish the child-lifetime tie before the child starts. This is a known limitation; the shim still reports an elevation failure and exits 1.

#### 3.4 `expand`

**Token:** `expand`

When advertised, `%VAR%` expands in `path`, `cwd`, and environment-override values. Unknown variables are preserved as written. Expansion uses the environment the shim was started in; a value cannot reference a variable the same file defines. `args` is never expanded.

If `expand` is not advertised, `%VAR%` is literal.

#### 3.5 `dp0`

**Token:** `dp0`

When advertised, `%~dp0` expands to a directory with a trailing backslash, at every occurrence:

- in `path`: the shim's own directory;
- in `args`, `cwd`, and environment-override values: the target executable's directory; for a bare `path`, the directory the name resolved into (§2.3).

`args` is the one field that expands `%~dp0` but not `%VAR%`.

If `dp0` is not advertised, `%~dp0` is literal.

#### 3.6 `shimdir`

**Token:** `shimdir`

When advertised, `%~shimdir%` expands to the shim's own directory with a trailing backslash in `args`, `cwd`, and environment values. Matching is ASCII case-insensitive. Both directory placeholders expand in one pass before `%VAR%`.

### 4. Capability advertisement

The second line of §2.6 is:

```text
Features: <feature> [<feature> ...]
```

- The literal prefix is `Features:`, followed by one space when at least one token is present.
- Tokens are separated by one or more spaces.
- A token matches `[a-z][a-z0-9-]*`.
- The line contains no duplicate token.
- The line is present even when the set is empty; in that case it is exactly `Features:`.
- Token order is not significant. Shim inspectors MUST treat the line as a set.
- The recommended order is `cwd env env-force expand dp0 shimdir elevate`.
- A shim inspector MUST ignore unknown tokens.
- Adding a token is backward-compatible. Removing or renaming a token is a breaking change.
- A shim MUST NOT advertise a feature it does not implement.

`Features:` lists optional features only; required behavior is not repeated. UTF-8 decoding and exit-code forwarding are required; child-lifetime behavior and long-path support are SHOULD-level.

### 5. Implementation conformance

A shim implementation conforms when it satisfies required behavior and its `Features:` line accurately reflects the optional features it implements.

A test suite is provided to verify conformance with this specification. A shim implementation may conform without using this suite if it satisfies the normative requirements. See Appendix A for the test suite.

External implementations SHOULD state the `Spec-Version` they target.

### 6. Diagnostic metadata

A shim SHOULD carry a `VERSIONINFO` resource so an installed copy can be inspected without running it. When present:

- `ProductVersion` MUST equal the `<version>` of §2.6; `FileVersion` MAY pad it to four parts.
- `Comments` MUST equal the `Features:` line of §2.6 verbatim.

A shim inspector MAY read the resource instead of running the shim. Omitting it still conforms; disagreeing with §2.6 does not.

### Appendix A: Test Suite

The test suite is one executable check of this specification. See [test/README.md](test/README.md) for how to run it and for the behaviors it cannot reach.

## Changelog

- 2026-12-28: Added `%~shimdir%`. Spec-Version bumped to 1.3.
- 2026-12-24: The entire specification has been reorganized to more closely resemble the Standards/RFC format.
- 2026-11-19: Added behavior of resolving bare `path` entry. Spec-Version bumped to 1.2.
- 2026-11-09: Added behavior of embedding diagnostic metadata. Spec-Version bumped to 1.1.
- 2026-11-09: Initial version of the specification.

## Copyright

This document is explicitly CC0 1.0 Universal.
