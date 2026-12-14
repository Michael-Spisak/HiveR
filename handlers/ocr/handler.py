#!/usr/bin/env python3
"""OCR job: /in/params.json + /in/<blob id> -> /out/searchable.pdf, text.json, result.json.

Never prints document text: the agent stores the log tail when a job fails.
"""

import json
import subprocess
import sys
import uuid

from PIL import Image, ImageSequence

# Magic bytes, not names: the input has none.
IMAGES = (b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff", b"II*\x00", b"MM\x00*")


def flatten(src):
    """One RGB/grey TIFF without transparency: the OCR tool refuses alpha channels."""
    pages = []
    for frame in ImageSequence.Iterator(Image.open(src)):
        img = frame.convert("RGBA") if frame.mode in ("RGBA", "LA", "P") else frame.copy()
        if img.mode == "RGBA":
            white = Image.new("RGBA", img.size, "white")
            img = Image.alpha_composite(white, img).convert("RGB")
        elif img.mode not in ("1", "L", "RGB"):
            img = img.convert("RGB")
        pages.append(img)
    out = "/tmp/input.tif"
    pages[0].save(out, save_all=True, append_images=pages[1:], compression="tiff_deflate")
    return out


def main():
    with open("/in/params.json", encoding="utf-8") as f:
        params = json.load(f)
    src = "/in/" + str(uuid.UUID(params["blob_id"]))
    with open(src, "rb") as f:
        head = f.read(8)
    args = ["ocrmypdf", "-l", "+".join(params.get("languages") or ["deu", "eng"]),
            "--output-type", "pdf", "--jobs", "2"]
    if head.startswith(b"%PDF-"):
        # Pages that already have text are kept as they are.
        args += ["--skip-text", "--invalidate-digital-signatures"]
    elif head.startswith(IMAGES):
        src = flatten(src)
        args += ["--image-dpi", "300"]
    else:
        sys.exit("unsupported file type: send PDF, PNG, JPEG or TIFF")
    out = "/out/searchable.pdf"
    subprocess.run(args + [src, out], check=True)

    # Read the text back from the result, so pages that already had text are included.
    text = subprocess.run(["pdftotext", "-enc", "UTF-8", out, "-"], check=True,
                          capture_output=True).stdout.decode("utf-8", "replace")
    pages = [p.strip() for p in text.split("\f")]
    if len(pages) > 1 and text.endswith("\f"):
        pages.pop()
    with open("/out/text.json", "w", encoding="utf-8") as f:
        json.dump([{"page": i, "text": t} for i, t in enumerate(pages, 1)], f, ensure_ascii=False)
    with open("/out/result.json", "w", encoding="utf-8") as f:
        json.dump({"pages": len(pages), "chars": sum(map(len, pages))}, f)


if __name__ == "__main__":
    main()
