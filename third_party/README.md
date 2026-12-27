# Third-party code with our changes

`einvoice-xdm`, `einvoice-xpath`, `einvoice-xpath-eval` and `einvoice-xslt-exec` 0.4.0 from
[einvoice-validator](https://github.com/einvoice-validator/einvoice-validator) (MIT, `LICENSES/MIT.txt` in each): the
XSLT engine that runs the official validation rules in our process (`asp::rules`). `[patch.crates-io]` in the workspace's
`Cargo.toml` puts these copies in place of the published crates.

Only what the published version refuses to load was added: `format-integer()` with zero pictures (Peppol BIS Billing
3.1.0), `castable as xs:time` and `item()` (PINT), `lower-case()`, `floor()`, `ceiling()`, and `adjust-date-to-timezone()` and
`adjust-dateTime-to-timezone()` with a literal timezone (PINT OM); and a bound of the work that a transformation may take
(`TransformOptions::max_work`), as anyone may send a document. Tests, examples and the lint
tables were left out. To see the difference: `diff -r` against `cargo vendor`'s copy of 0.4.0.

Remove a directory and its line in `Cargo.toml` when a release of the crate has such a bound and loads every rule set of `asp::rules`
(the test `every_rule_set_loads`).
