# The text of a PDF, a JSON line for each page, printed as it is read: what was printed before the time is up or the reader falls over is still of use.
# Run by documents.rs in the sandbox: python -I pdf_text.py FILE SECONDS MOST_BYTES
import json
import logging
import re
import sys
import time
import unicodedata

MOST_FIELDS = 2000
# A font gives one shape for a kanji and for the radical that looks the same, and for two letters written as one: a browser's PDF says U+2F6C where the page
# had U+76EE, and the word is not found by its own letters. These are put back; nothing else is changed.
LOOKALIKES = re.compile("[\u2e80-\u2fdf\ufb00-\ufb06]")


def say(**what):
    sys.stdout.buffer.write(json.dumps(what, ensure_ascii=False).encode("utf-8", "replace") + b"\n")
    sys.stdout.buffer.flush()


def main():
    path, seconds, most = sys.argv[1], float(sys.argv[2]), int(sys.argv[3])
    began = time.monotonic()
    try:
        import pypdf
        from pypdf.errors import DependencyError, FileNotDecryptedError
    except ImportError:
        return say(error="no reader")
    logging.disable(logging.CRITICAL)
    try:
        reader = pypdf.PdfReader(path, strict=False)
        # (many are locked against changes alone, and open with no password)
        if reader.is_encrypted and not reader.decrypt(""):
            return say(error="password")
        total = len(reader.pages)
    except DependencyError:
        return say(error="encryption")
    except FileNotDecryptedError:
        return say(error="password")
    except Exception as error:
        return say(error="broken", why=type(error).__name__)
    say(pages=total)
    said = 0
    for at in range(total):
        if time.monotonic() - began > seconds:
            return say(stopped="time")
        if said > most:
            return say(stopped="size")
        try:
            text = reader.pages[at].extract_text() or ""
        except DependencyError:
            return say(error="encryption")
        except Exception:
            say(page=at + 1, failed=True)
            continue
        text = LOOKALIKES.sub(lambda found: unicodedata.normalize("NFKC", found[0]), text[: most + 1])
        said += len(text.encode("utf-8", "replace"))
        say(page=at + 1, text=text)
    # What was filled in to a form is not in the page's own text.
    try:
        fields = reader.get_fields() or {}
        for name, field in list(fields.items())[:MOST_FIELDS]:
            value = field.get("/V")
            if value not in (None, "", "/Off"):
                say(field=str(name)[:200], value=str(value)[:4000])
    except Exception:
        pass


main()
