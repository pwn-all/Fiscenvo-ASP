#!/usr/bin/env python3
"""The rules this service runs (crates/asp/src/rules.rs: phive-rules from Maven Central) against the files their
publishers offer today: every assertion with its context, severity, test and text, and every helper definition.
Run it when a release is added to rules.rs, and each quarter. Downloads both sides, stores nothing, exit 1 on any
difference: `python3 -I scripts/compare-rules.py`.
"""
import hashlib
import io
import re
import sys
import urllib.request
import xml.etree.ElementTree as ET
import zipfile

XSL, SVRL, SCH = "{http://www.w3.org/1999/XSL/Transform}", "{http://purl.oclc.org/dsdl/svrl}", "{http://purl.oclc.org/dsdl/schematron}"
MAVEN = "https://repo1.maven.org/maven2/com/helger/phive/rules/"
VERSION = "5.1.4"
DOCS = "https://docs.peppol.eu/"
GITHUB = "https://github.com/"
CEN = "ConnectingEurope/eInvoicing-EN16931/releases/download/validation-1.3.16/en16931-ubl-1.3.16.zip"
KOSIT = "itplr-kosit/xrechnung-schematron/releases/download/v2.6.0/xrechnung-3.0.2-schematron-2.6.0.zip"
UPCOMING = ("", "upcoming/")


def pairs():
    """(archive, path in it, official address, end of the path in it when it is a ZIP)"""
    for country, name, path in (
        ("aunz", "pint-aunz", "pint-aunz/{}/xslt/billing 1.1.3 1.1.4"), ("aunz", "pint-aunz-sb", "pint-aunz/{}/xslt/selfbilling 1.1.3 1.1.4"),
        ("eu", "pint-eu", "pint-eu/{}/xslt 1.1.1 1.1.2"), ("jp", "pint-jp", "pint-jp/{}/xslt 1.1.3 1.2.0"),
        ("jp", "pint-jp-sb", "pint-jp-sb/{}/xslt 1.1.3 1.2.0"), ("jp", "pint-jp-ntr", "pint-jp-ntr/{}/xslt 1.1.3 1.2.0"),
        ("my", "pint-my", "pint-my/{}/xslt/billing 1.3.1 1.3.2"), ("my", "pint-my-sb", "pint-my/{}/xslt/selfbilling 1.3.1 1.3.2"),
        ("sg", "pint-sg", "pint-sg/{}/xslt 1.4.1 1.5.0"),
        ("om", "pint-om", "pint-om/{}/billing 1.0.1"), ("om", "pint-om-sb", "pint-om/{}/selfbilling 1.0.1"),
    ):
        path, *versions = path.split()
        for version, when in zip(versions, UPCOMING):
            for kind in ("invoice", "creditnote")[: 1 if country == "jp" else 2]:
                for file in ("UBL-validation-preprocessed", "jurisdiction-aligned-rules", "EN16931-aligned-rules")[: 3 if country == "eu" else 2]:
                    yield ("peppol-pint", f"{path.format(version)}/PINT-{file}.xslt", f"{DOCS}poac/{country}/{when}{name}/resources.zip",
                           f"trn-{kind}/schematron/PINT-{file}.xslt")
    for version, when in zip(("2026.5", "2026.11"), UPCOMING):
        for guide, file in (("billing", "CEN-EN16931-UBL"), ("billing", "PEPPOL-EN16931-UBL"), ("self-billing", "PEPPOL-EN16931-UBL-SB")):
            yield "peppol", f"openpeppol/{version}/xslt/{file}.xslt", f"{DOCS}poacc/{guide}/3.0/{when}files/{file}.sch", None
    yield "en16931", "1.3.16/ubl/EN16931-UBL-validation.xslt", GITHUB + CEN, "xslt/EN16931-UBL-validation.xslt"
    yield "xrechnung", "3.0.2/XRechnung-UBL-validation.xslt", GITHUB + KOSIT, "ubl/XRechnung-UBL-validation.xsl"
    for version, tag in (("13", "2026-05-21"), ("14", "2026-11-27")):
        yield ("simplerinvoicing", f"simplerinvoicing/si-ubl-2.0.3.{version}.xslt",
               f"https://codeload.github.com/peppolautoriteit-nl/validation/zip/refs/tags/{tag}", "xsl/si-ubl-2.0.xsl")


def rules(xml):
    """The assertions, and the definitions by kind and name, of a Schematron or of the XSLT compiled from one."""
    squeeze = lambda s: re.sub(r"\s+", "", s or "")
    root, asserts, defs = ET.fromstring(xml), set(), {}
    parents = {child: parent for parent in root.iter() for child in parent}
    for a in [*root.iter(SVRL + "failed-assert"), *root.iter(SVRL + "successful-report"), *root.iter(SCH + "assert"), *root.iter(SCH + "report")]:
        up = parents[a]
        while up.tag not in (XSL + "template", SCH + "rule"):
            up = parents[up]
        given = {x.get("name"): "".join(x.itertext()) for x in a.findall(XSL + "attribute")} | a.attrib
        # Values the text quotes from the document are elements in both forms.
        words = a if a.tag.startswith(SCH) else a.find(SVRL + "text")
        text = "".join([words.text or ""] + [("" if c.tag in (SCH + "value-of", SCH + "name") else "".join(c.itertext())) + (c.tail or "") for c in words])
        asserts.add((squeeze(up.get("match") or up.get("context")), given.get("id"), given.get("flag"), squeeze(given["test"]), squeeze(text)))
    for d in [*root.iter(XSL + "variable"), *root.iter(SCH + "let")]:
        defs.setdefault(("variable", d.get("name")), set()).add(squeeze(d.get("select") or d.get("value")))
    for f in root.iter(XSL + "function"):
        body = "".join(ET.canonicalize(ET.tostring(c, encoding="unicode"), rewrite_prefixes=True, strip_text=True) for c in f)
        defs.setdefault(("function", f.get("name")), set()).add(squeeze(body))
    return asserts, defs


def fetch(url, cache={}):
    if url not in cache:
        with urllib.request.urlopen(url, timeout=120) as r:
            cache[url] = r.read()
    return cache[url]


def main():
    pinned, different, files = open("crates/asp/src/rules.rs", encoding="utf-8").read(), 0, 0
    for module, path, url, inner in pairs():
        jar = fetch(f"{MAVEN}phive-rules-{module}/{VERSION}/phive-rules-{module}-{VERSION}.jar")
        assert hashlib.sha256(jar).hexdigest() in pinned, f"{module}: not the archive rules.rs pins"
        ours, our_defs = rules(zipfile.ZipFile(io.BytesIO(jar)).read(f"external/schematron/{path}"))
        official = fetch(url)
        if inner:
            z = zipfile.ZipFile(io.BytesIO(official))
            official = z.read(next(n for n in z.namelist() if n.endswith(inner)))
        theirs, their_defs = rules(official)
        # Each compiler adds variables of its own; a definition both have must be the same.
        defs = [k for k in our_defs.keys() & their_defs.keys() if our_defs[k] != their_defs[k]]
        same = ours == theirs and not defs
        files, different = files + 1, different + (not same)
        print("same     " if same else "DIFFERENT", len(theirs), path, "" if same else (sorted(ours ^ theirs)[:4], defs[:4]))
    print(f"{files} files, {different} different")
    sys.exit(different > 0)


if __name__ == "__main__":
    main()
