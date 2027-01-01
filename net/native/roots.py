"""Embed the same Mozilla certificate DER as the frozen wreq Cargo.lock."""
import ast, hashlib, pathlib, re, tarfile, sys
from pathlib import Path
crate = Path(sys.argv[1])
if hashlib.sha256(crate.read_bytes()).hexdigest() != 'b96554aa2acc8ccdb7e1c9a58a7a68dd5d13bccc69cd124cb09406db612a1c9b':
    raise ValueError("expected webpki-root-certs 1.0.9")
with tarfile.open(crate) as src:
    text=src.extractfile("webpki-root-certs-1.0.9/src/lib.rs").read().decode()
roots=[ast.literal_eval(x) for x in re.findall(r'CertificateDer::from_slice\((b".*?")\)',text)]
assert len(roots)>100
with Path("vendor/roots.inc").open("w") as out:
    for cert in roots:
        print('{"'+''.join('\\x%02x'%b for b in cert)+'",'+str(len(cert))+'},',file=out)
print(len(roots),"embedded roots")
