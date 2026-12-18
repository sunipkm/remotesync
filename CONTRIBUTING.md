# Contributing to RemoteSync

This document is intended for anyone, human or agent, contributing code or documentation to RemoteSync.
It defines the conventions that every change must follow.
Building, testing and releasing are described in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## Code Conventions

- `unwrap`, `expect`, `panic!`, `unreachable!`, `todo!` and `unimplemented!` are not permitted outside tests (workspace lints in `Cargo.toml`; `clippy.toml` exempts tests).
  Errors are returned or handled locally.
- Mutexes are locked with `Locked::locked()` (`remotesync-net`), which recovers from poisoning.
- Strings that may contain non-ASCII text are sliced with `get()`, not byte indexing.
- System calls go through `rustix`.
  Raw `libc` is used only where `rustix` does not provide the function, with a comment stating why.
- `#[non_exhaustive]` is not used, as it requires catch-all match arms that conceal new variants.

CI enforces these conventions with clippy (`-D warnings`) and a check for `#[non_exhaustive]`.

## Documentation Style

These rules record the maintainer's corrections to drafted text, with examples.
Apply every rule to the whole document being edited, not only to the sentence that prompted it.

### Register

- Write in a formal technical register.
  State what the software is, requires and does; do not address the reader conversationally.
- Prefer precise verbs: "requires", "supports", "permits", "is rejected", over "needs", "can", "gets", "is refused".
- Describe capabilities as capabilities: "The desktop app supports self-update", not "The desktop app updates itself".
- Do not use colloquial or clever phrasing, asides in parentheses that add no information, or sentences that restate a heading.
- Do not explain RemoteSync by comparison with other products (Parsec, Telegram, Deskflow).
  Describe its behavior directly.
- Use "X's own Y", "its own", "your own" extremely sparingly.
- Do not list negatives as "no X, no Y" or "needs no X, no Y and no Z".
  Use "without X or Y", or state what is used instead.

| Drafted                                                                   | Revised                                                                                                                    |
| ------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- |
| RemoteSync needs a server of your own                                     | RemoteSync requires a central coordination and relay server, accessible from all your devices (preferably on the internet) |
| Devices connect directly when they can                                    | Devices connect directly when possible                                                                                     |
| The desktop app updates itself                                            | The desktop app supports self-update                                                                                       |
| As in Parsec, the server determines which devices belong to which account | The server determines which devices belong to which account                                                                |
| each computer applies its own keyboard layout                             | each computer applies its local keyboard layout                                                                            |
| Its devices are each other's own devices                                  | Its devices belong to the same account                                                                                     |

### Precision

- Name every component exactly: coordination server, relay, enrollment key, managed device, sponsor, administration TUI.
  Use one name per concept throughout all documents.
- Add the qualifier that removes ambiguity.
- Define a key term with its abbreviation at first use, then use the abbreviation: "Capability Signing Key (CSK)".
- Use "peer" for the other end of a connection, not "side".
- Use "sign in" and "sign out" for remote accounts (RemoteSync, GitHub), and "log in" and "log out" for the operating system session on the device: "sign in with GitHub", "before the user logs in".
  Quote UI labels exactly as the app shows them, and match the surrounding text to the label ("Start when you log in": "starts at login").
- Pronouns must have one clear referent; repeat the noun if in doubt.

| Drafted                                              | Revised                                                   |
| ---------------------------------------------------- | --------------------------------------------------------- |
| If the domain uses Cloudflare                        | If the domain uses Cloudflare as the DNS provider         |
| it is not reachable from the network                 | it is not reachable from the network (UNIX-domain socket) |
| Machines that belong to no person                    | Machines that belong to no single person                  |
| its devices are disconnected                         | associated devices are disconnected                       |
| Both sides then probe each other                     | Both peers then probe each other                          |
| the user is told which one to update                 | the user is told which peer to update                     |
| the server's own firewall                            | the server-side firewall                                  |
| It is a read-only system… (referring to the service) | The sandbox provides a read-only file system…             |

### Content

- **State the audience** in the first sentence of each document: "This document is intended for system administrators deploying…".
- **Follow every risk with its mitigation**, phrased as a recommendation: "Restricting sign-in to a GitHub organization is recommended."
- **State responsibility boundaries**: what RemoteSync does, and what it leaves to other components (for example, SSH authentication is handled by the SSH daemon on the target device).
- **State what data is collected and stored**, and link to the complete list.
- **User-facing notices describe access and its effect, not implementation**: what RemoteSync can do, for whom, and what it means for the user.
  Omit mechanisms ("a udev rule for `/dev/uinput`", "an invisible strip at the screen edges", "a keyboard hook") and internal limits; keep facts that affect security, such as running with system privileges.
- **Give operational guidance** where it simplifies administration (for example, the organization administrator should also be the server administrator, and sign in first).
- **Write procedures in order**, with sequence words: "Install the application. Then open the app…".
- **Verify every claim against the code** before writing it.
  Never leave placeholders (`XXX`, example links) in committed text.
- **Link protocols and external concepts to their specification** at first mention in each document: mDNS to RFC 6762, ALPN to RFC 7301, WebSocket to RFC 6455.
  A placeholder link left by the maintainer is a request to find the authoritative source.
- Do not include implementation detail a reader of that document does not need; move it to the design documents.
- **Do not record status that changes over time**, such as "not yet released" or "(unreleased)".
  It becomes stale, and can reach a release commit.
  State the lasting rule instead: "A version that has not been released may still change; once released, its messages and fields are fixed."
- **State rules generally**, not for one version or case: "an older device", not "a 1.0 device".
- **State rules completely**: name every case a rule covers, with the correct noun ("whether a field is required or optional", not "whether the message is…").

### Sentences and Lines

- **One sentence per line** (semantic line breaks).
  Never wrap a sentence across lines at a fixed column, and never place two sentences on one line.
  This keeps diffs limited to the sentence that changed.
- **One statement per sentence.**
  Split compound sentences rather than chaining clauses with "and … and".
- **No line starts with a lowercase word**, such as a product name (iroh, macOS).
  Reword the sentence so it begins with a capital; do not join it onto the previous line.
- Do not run a Markdown formatter over documents: formatters join and rewrap lines.
  The repository's `.vscode/settings.json` disables formatting of Markdown in VS Code.
- Inside list items, continuation sentences are indented to the item's text.
- Check grammar, including subject-verb agreement and punctuation (no doubled periods).

| Drafted                                                              | Revised                                                    |
| -------------------------------------------------------------------- | ---------------------------------------------------------- |
| iroh upgrades a relayed connection to a direct one in place…         | A relayed connection is upgraded to a direct one in place… |
| macOS then blocks it on first launch                                 | On first launch, macOS then blocks it                      |
| …encrypted, and the relay server does not track…, and only collects… | …encrypted. The server does not track…, and only collects… |

### Formatting

- Headings use Title Case: "Data Stored and Collected", "Hardening Checklist".
- Callouts use GitHub's syntax, every line quoted:

  ```markdown
  > [!NOTE]
  > Backups contain the same secrets as the database.
  ```

- Introduce a checklist or table with a sentence when its purpose is not obvious from the heading.
- Use tables for reference material (commands, options, ports, statuses) and numbered lists for procedures.
- Tables keep one row per line, with aligned columns.
- Command examples go in fenced code blocks, with short comments.
