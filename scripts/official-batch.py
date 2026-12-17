"""scripts/official-validate.sh --batch DIR. Read DIR/{billing,self}/{invoice,creditnote}/*.xml."""
import json
from pathlib import Path
import subprocess
import re
import sys
import tempfile
import xml.etree.ElementTree as ET


def schema_results(files, schema):
    # Compile the schema once per group. Require a definite result for every file.
    result = subprocess.run(["xmllint", "--noout", "--nonet", "--schema", schema, *files],
                            stderr=subprocess.PIPE, text=True)
    results = {}
    for line in result.stderr.splitlines():
        for suffix, valid in ((" fails to validate", False), (" validates", True)):
            if line.endswith(suffix):
                results[Path(line.removesuffix(suffix))] = valid
    if result.returncode not in (0, 3) or results.keys() != set(files):
        raise RuntimeError(result.stderr[-2000:])
    return results


def validate(cache, version, directory, profile, kind):
    files = sorted((directory / profile / kind.lower()).glob("*.xml"))
    if not files:
        return
    xsd = schema_results(files, cache / f"ubl/xsd/maindoc/UBL-{kind}-2.1.xsd")
    suffix = "-sb" if profile == "self" else ""
    rules = cache / f"pint-ae{suffix}-{version}/trn-{kind.lower()}/schematron"
    failures = {file: set() for file in files}
    aborted = {}
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        source = Path(tmp) / "in"
        source.mkdir()
        for file in files:
            if xsd[file]:
                (source / file.name).symlink_to(file.resolve())
        if any(xsd.values()):
            for name in ("PINT-UBL-validation-preprocessed", "PINT-jurisdiction-aligned-rules"):
                out = Path(tmp) / name
                out.mkdir()
                proc = subprocess.run(["java", "-XX:TieredStopAtLevel=1", "-XX:ActiveProcessorCount=2", "-Xmx512m", "-jar", cache / "saxon.jar",
                                f"-s:{source}", f"-xsl:{rules / name}.xslt", f"-o:{out}"], stderr=subprocess.PIPE, text=True)
                # A dynamic error (XPTY0004, FORG0001) can stop one document's transformation: that stylesheet
                # gives no verdict for it, the validation fails, and only the other stylesheet's rules are known.
                errors = re.findall(r"^While processing (.+?\.xml):", proc.stderr, re.M)
                if proc.returncode:
                    if proc.returncode != 2 or not errors or f"{len(errors)} transformation" not in proc.stderr:
                        raise RuntimeError(proc.stderr[-3000:])
                    for filename in errors:
                        aborted.setdefault(filename, []).append(name)
                for file in files:
                    if xsd[file] and file.name not in errors:
                        report = ET.parse(out / file.name)
                        for failure in report.iter("{http://purl.oclc.org/dsdl/svrl}failed-assert"):
                            if failure.get("flag") == "fatal":
                                failures[file].add(failure.attrib["id"])
    for file in files:
        stopped = ",".join(aborted.get(file.name, [])) or None
        print(json.dumps(dict(aborted=stopped, id=f"{profile}/{kind.lower()}/{file.stem}",
                              xsd=xsd[file], fatal=sorted(failures[file]))))


if __name__ == "__main__":
    cache, version, directory = sys.argv[1:]
    ids = {a.attrib["id"] for suffix in ("", "-sb")
           for path in Path(cache).glob(f"pint-ae{suffix}-{version}/trn-*/schematron/*.sch")
           for a in ET.parse(path).iter() if a.get("flag") == "fatal" and a.get("id")}
    (Path(directory) / "rules").write_text("\n".join(sorted(ids)))
    for profile in ("billing", "self"):
        for kind in ("Invoice", "CreditNote"):
            validate(Path(cache), version, Path(directory), profile, kind)
