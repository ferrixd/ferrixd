# The plugin catalog

One TOML file per plugin. The
[catalog page](https://ferrixd.github.io/ferrixd/reference/plugin-catalog) is
made from these files.

## Adding a plugin

1. Copy [`flauschcode-seen.toml`](flauschcode-seen.toml) to `<name>.toml` and
   fill it in.
2. Run `python3 ci/plugins/catalog.py --write` (Python 3.11 or newer). It
   checks the entry and updates the page.
3. Open a pull request against `dev` with both files. Say how you tested the
   plugin.

A plugin is accepted when

- its source is public, under a license that lets others use and change it;
- it builds from the revision named, with the steps in its README;
- `ferrixd plugin inspect` reports no problems, and it was tried on a server
  of the version in `tested`;
- it asks for no more grants than it uses, and its README says what each is
  for;
- the entry says so if the plugin sends anything to other servers, stores what
  people write, or can ban;
- it does what the entry says, and nothing harmful or hidden.

An entry is a listing, not an endorsement or a review of the code. Entries of
plugins that no longer load, have a known security problem or lost their
source are removed. To report one, open an issue; for a security problem,
follow [SECURITY.md](../SECURITY.md).

To update an entry, change `version`, `revision` and `tested` together.

## Fields

| Field | | |
| --- | --- | --- |
| `name` | required | lower case, digits and `-`; also the file name. Prefix a common word with yours: `example-greeter` |
| `summary` | required | what it does, in one line, without a full stop |
| `kind` | required | `community`; `official` is for plugins in `examples/plugins/` |
| `version` | required | the plugin's version |
| `license` | required | SPDX expression |
| `maintainer` | required | who answers for it: a person, project or GitHub name |
| `source` | required | `https://` address of the source |
| `revision` | community | the commit ID or version tag this entry describes; not a branch |
| `abi` | required | the plugin ABI it needs: `ferrixd plugin inspect` shows it (*uses*), and it is `abi` in the manifest |
| `ferrixd` | required | the oldest ferrixd version it works with |
| `tested` | community | the ferrixd version it was tried with |
| `capabilities` | required | the grants it needs, `[]` for none |
| `language` | optional | the language of its messages, if not English |
| `description` | required | a few sentences: what one has to know before installing it |
| `config` | required | the `[plugins…]` tables an operator needs, as a working example |
| `settings` | optional | what each key of `[plugins.config.<name>]` means |

## Official plugins

They are the reference for plugin authors, so there are few of them. A new one
needs a reason: it shows something the others don't. It lives in
`examples/plugins/<name>/` with a manifest, a README and unit tests, and
`ci/plugins/plugins.py` has to check what it does on a running server.
