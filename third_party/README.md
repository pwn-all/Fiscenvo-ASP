# Third-party code with our changes

`einvoice-xdm`, `einvoice-xpath`, `einvoice-xpath-eval` and `einvoice-xslt-exec` 0.4.0 from
[einvoice-validator](https://github.com/einvoice-validator/einvoice-validator) (MIT, `LICENSES/MIT.txt` in each): the
XSLT engine that runs the official validation rules in our process (`asp::rules`). `[patch.crates-io]` in the workspace's
`Cargo.toml` puts these copies in place of the published crates.

Only what the published version refuses to load was added: `format-integer()` with zero pictures (Peppol BIS Billing
3.1.0), `castable as xs:time` and `item()` (PINT), `lower-case()`, `floor()`, `ceiling()`, and `adjust-date-to-timezone()` and
`adjust-dateTime-to-timezone()` with a literal timezone (PINT OM). And, as anyone may send a document, bounds of what a
transformation may take:

* the work (`TransformOptions::max_work`), the digits of a number, the text that becomes a sequence of its characters, the
  different names of a document; a limit that a function meets is never set aside by `and` or `or`;
* the children of a name are read from the index that the descendants were read from, so that what each line asks of the
  document costs no walk over all lines;
* `transform_compact` keeps no text of its result, which the observer has read.

And one function that is not of XSLT: `source-offset(node)`, the byte of the document's text at which the element begins. With
it a finding names its place without a walk over the siblings before it (`asp::rules`, `with_offsets`).

Tests, examples and the lints but `unsafe_code = "forbid"` were left out. To see the difference:
`curl -sSL https://static.crates.io/crates/einvoice-xdm/einvoice-xdm-0.4.0.crate | tar xz`, then `diff -r` against that.

`toolchain.txt` and `ubl.txt` are no code: the licences of what the Rust toolchain links into the programs, and the notice of
the UBL standard, for `THIRD-PARTY-LICENSES` (`scripts/licenses.sh`).

Remove a directory and its line in `Cargo.toml` and `fuzz/Cargo.toml` when a release of the crate has such a bound and loads
every rule set of `asp::rules` (`make official`, the test `our_engine_decides_as_saxon_does`).
