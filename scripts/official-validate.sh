#!/usr/bin/env bash
# Validates XML files against the OFFICIAL artefacts, which are downloaded (never committed: OpenPeppol's terms
# forbid redistribution) into .cache/official and checked against pinned SHA-256 sums:
#   UBL 2.1 XSD (OASIS), PINT AE and PINT AE Self-Billing Schematron of the version PINT_AE_VERSION (current
#   1.0.5, the default, or legacy 1.0.4: the same list as asp::pint::VERSIONS), AE TDD 1.0.5 XSD + Schematron,
#   Peppol Reporting TSR 1.0 and EUSR 1.1 XSD + Schematron, Peppol MLS 1.1 (UBL ApplicationResponse) Schematron.
# The Schematron is XSLT 2.0, run with Saxon-HE. Requires java 17+, xmllint, curl, unzip, sha256sum.
# Usage: [PINT_AE_VERSION=1.0.4] scripts/official-validate.sh file.xml...   (exit 1 on any XSD error or fatal assertion)
# This is a test and CI tool; the service itself does not run Java (see docs/ARCHITECTURE.md, "Validation").
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CACHE="${OFFICIAL_CACHE:-$ROOT/.cache/official}"
mkdir -p "$CACHE"
fetch() { # name sha256 url [fallback_url...]: takes the file's place only once its sum is checked; a cached copy too
  local name="$1" sum="$2"
  shift 2
  local f="$CACHE/$name"
  if [ ! -f "$f" ]; then
    local ok=0 url
    for url in "$@"; do
      if curl -fsSL --retry 3 --retry-all-errors -o "$f.tmp.$$" "$url"; then
        if echo "$sum  $f.tmp.$$" | sha256sum -c --quiet - >/dev/null 2>&1; then
          mv "$f.tmp.$$" "$f"
          ok=1
          break
        else
          rm -f "$f.tmp.$$"
          echo "checksum mismatch: $url" >&2
          exit 2
        fi
      fi
      rm -f "$f.tmp.$$"
    done
    [ "$ok" = 1 ] || { echo "download failed: $1" >&2; exit 2; }
  fi
  echo "$sum  $f" | sha256sum -c --quiet - >/dev/null 2>&1 || { rm -f "$f"; echo "checksum mismatch: $name" >&2; exit 2; }
}
# On the next release: add its line, keep the previous one as legacy, drop the oldest (asp::pint::VERSIONS too).
V="${PINT_AE_VERSION:-1.0.5}"
case "$V" in
  1.0.5)
    PINT_URL=https://docs.peppol.eu/poac/ae/v1.0.5; PINT_SUM=93197ec3f64e644a71ca0753e830a99f859054797d149556970e1e1c1741fbb9
    SB_SUM=27041c5076da1b436a77b1171afc065c1f3cfbbe588869018c3f7f259db5c2a9 ;;
  1.0.4)
    # 1.0.4 has no versioned URL: the unversioned page serves it (as of 2026-12-16). Once it moves on, the pinned
    # sums fail loudly; a copy already in the cache keeps working.
    PINT_URL=https://docs.peppol.eu/poac/ae; PINT_SUM=1e8b0bd595c672ac9d6fc886ddd0eb8027cb39a1d26bebdcb1ada37b7eee491f
    SB_SUM=7e6e58f120132dd2d2a6acf21b4a9318f0d07f2685c30ff282fae0e2a6613d15 ;;
  *) echo "PINT_AE_VERSION must be 1.0.5 or 1.0.4" >&2; exit 2 ;;
esac
fetch saxon.jar 491d8edf4ec811d15c2b2417b007218b9b938f15e4dfbad004025beb4e70e960 \
  https://repo1.maven.org/maven2/net/sf/saxon/Saxon-HE/10.9/Saxon-HE-10.9.jar \
  https://maven-central.storage-download.googleapis.com/maven2/net/sf/saxon/Saxon-HE/10.9/Saxon-HE-10.9.jar
fetch ubl.zip 60b80d76394a8a2add90723ecb8e0e2e9d826775de9749df37a72d60703f86ed \
  https://docs.oasis-open.org/ubl/os-UBL-2.1/UBL-2.1.zip
fetch "pint-ae-$V.zip" "$PINT_SUM" "$PINT_URL/pint-ae/resources.zip"
fetch "pint-ae-sb-$V.zip" "$SB_SUM" "$PINT_URL/pint-ae-sb/resources.zip"
fetch ae-tdd.zip f527ee1ff5d851397f9a12f6d47e804d116c769cf29a7c5c50c9fe0dda0bba5b \
  https://docs.peppol.eu/poac/ae/v1.0.5/ae-tdd/resources.zip
fetch tsr.zip d4f7146ef683e1977105b45cc93c5873978ef8400850eb257d03b983ca05f245 \
  https://docs.peppol.eu/edelivery/specs/reporting/tsr/resources.zip
fetch eusr.zip 1c0fbd3785d8384b29a440148d624c88869f23117d83459ce35322bd8f1d04b3 \
  https://docs.peppol.eu/edelivery/specs/reporting/eusr/resources.zip
fetch mls.zip 49324440bb8fd2f37948cf7172b9f54d6e40a9b8fab8523b5c54ee9ba3c9e38b \
  https://docs.peppol.eu/edelivery/specs/mls/v1.1.0/mls/resources.zip
# Several runs may share the cache (parallel tests): each unpacks into its own directory and the first to finish
# puts it in place; the others drop theirs.
for z in ubl "pint-ae-$V" "pint-ae-sb-$V" ae-tdd tsr eusr mls; do
  if [ ! -d "$CACHE/$z" ]; then
    unzip -q "$CACHE/$z.zip" -d "$CACHE/$z.tmp.$$" || { rm -rf "$CACHE/$z.tmp.$$"; exit 2; }
    mv -T "$CACHE/$z.tmp.$$" "$CACHE/$z" 2>/dev/null || rm -rf "$CACHE/$z.tmp.$$"
    [ -d "$CACHE/$z" ] || { echo "could not unpack $CACHE/$z.zip into $CACHE/$z" >&2; exit 2; }
  fi
done
# The TDD schema imports UBL common schemas by URL; point them at the local copies.
if [ ! -f "$CACHE/ae-tdd/local.xsd" ]; then
  sed "s#https://docs.oasis-open.org/ubl/os-UBL-2.1/xsdrt/common/#$CACHE/ubl/xsdrt/common/#g" "$CACHE/ae-tdd/common/peppol-tdd-1.0.0.xsd" > "$CACHE/ae-tdd/local.xsd.$$"
  mv "$CACHE/ae-tdd/local.xsd.$$" "$CACHE/ae-tdd/local.xsd"
fi

# Batch inputs are grouped by the intended profile and document kind, even when identifiers are mutated.
if [[ ${1:-} == --batch ]]; then
  exec python3 -I "$ROOT/scripts/official-batch.py" "$CACHE" "$V" "$2"
fi

svrl_fatals() {
  python3 -I -c '
import re,sys
s=open(sys.argv[1],encoding="utf-8").read()
for a in re.findall(r"<svrl:failed-assert(.*?)</svrl:failed-assert>",s,re.S):
    if "flag=\"fatal\"" in a:
        print(re.sub(r"\s+"," ",re.search(r"<svrl:text>(.*?)</svrl:text>",a,re.S).group(1)).strip())
' "$1"
}

status=0
out=""; trap 'rm -rf "$out"' EXIT
for xml in "$@"; do
  out="$(mktemp -d)"
  if grep -q "urn:peppol:schema:taxdata:1.0" "$xml"; then
    xsd="$CACHE/ae-tdd/local.xsd"; xslts=("$CACHE/ae-tdd/trn-tdd/schematron/peppol-ae-tdd.xslt")
  elif grep -q "urn:fdc:peppol:transaction-statistics-report:1.0" "$xml"; then
    xsd="$(ls "$CACHE"/tsr/trn-transaction_statistics/xsd/*.xsd)"; xslts=("$(ls "$CACHE"/tsr/trn-transaction_statistics/schematron/*.xslt)")
  elif grep -q "urn:peppol:edec:mls:1.0" "$xml"; then
    xsd="$CACHE/ubl/xsd/maindoc/UBL-ApplicationResponse-2.1.xsd"; xslts=("$(ls "$CACHE"/mls/trn-mls/schematron/*.xslt)")
  elif grep -q "urn:fdc:peppol:end-user-statistics-report:1.1" "$xml"; then
    xsd="$(ls "$CACHE"/eusr/trn-end_user_statistics/xsd/*.xsd)"; xslts=("$(ls "$CACHE"/eusr/trn-end_user_statistics/schematron/*.xslt)")
  else
    if grep -q "<CreditNote\|:CreditNote " "$xml"; then kind=creditnote; xsd="$CACHE/ubl/xsd/maindoc/UBL-CreditNote-2.1.xsd"; else kind=invoice; xsd="$CACHE/ubl/xsd/maindoc/UBL-Invoice-2.1.xsd"; fi
    if grep -q "selfbilling-1@ae-1" "$xml"; then p="$CACHE/pint-ae-sb-$V"; else p="$CACHE/pint-ae-$V"; fi
    xslts=("$p/trn-$kind/schematron/PINT-UBL-validation-preprocessed.xslt" "$p/trn-$kind/schematron/PINT-jurisdiction-aligned-rules.xslt")
  fi
  if ! xmllint --noout --nonet --schema "$xsd" "$xml" 2>"$out/xsd.log"; then
    echo "FAIL  $xml (XSD)"; sed 's/^/      /' "$out/xsd.log"; status=1; rm -rf "$out"; continue
  fi
  bad=0
  for x in "${xslts[@]}"; do
    java -jar "$CACHE/saxon.jar" -s:"$xml" -xsl:"$x" -o:"$out/r.svrl" 2>/dev/null
    msgs="$(svrl_fatals "$out/r.svrl")"
    if [ -n "$msgs" ]; then bad=1; echo "$msgs" | sed 's/^/      /'; fi
  done
  if [ $bad = 1 ]; then echo "FAIL  $xml (Schematron)"; status=1; else echo "ok    $xml"; fi
  rm -rf "$out"
done
exit $status
