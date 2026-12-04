"""Install fixed JSONL/Parquet import fixtures; no optional Python dependencies."""
import base64
from pathlib import Path
import shutil
import sys

source = Path(__file__).resolve().parent.parent / 'data'
target = Path(sys.argv[1])
target.mkdir(parents=True, exist_ok=True)
shutil.copyfile(source / 'docs.jsonl', target / 'docs.jsonl')
(target / 'docs.parquet').write_bytes(base64.b64decode(
    (source / 'docs.parquet.b64').read_text().strip(), validate=True))
