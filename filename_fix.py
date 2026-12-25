from dataclasses import dataclass
import unicodedata
from urllib.parse import unquote_to_bytes


@dataclass
class NameFixResult:
    fixed: str
    changed: bool
    reasons: list[str]


_CHOSEONG = "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ"
_JUNGSEONG = "ㅏㅐㅑㅒㅓㅔㅕㅖㅗㅘㅙㅚㅛㅜㅝㅞㅟㅠㅡㅢㅣ"
_JONGSEONG = [
    "", "ㄱ", "ㄲ", "ㄳ", "ㄴ", "ㄵ", "ㄶ", "ㄷ", "ㄹ", "ㄺ", "ㄻ", "ㄼ",
    "ㄽ", "ㄾ", "ㄿ", "ㅀ", "ㅁ", "ㅂ", "ㅄ", "ㅅ", "ㅆ", "ㅇ", "ㅈ", "ㅊ",
    "ㅋ", "ㅌ", "ㅍ", "ㅎ",
]
_DOUBLE_JONG = {
    ("ㄱ", "ㅅ"): "ㄳ",
    ("ㄴ", "ㅈ"): "ㄵ",
    ("ㄴ", "ㅎ"): "ㄶ",
    ("ㄹ", "ㄱ"): "ㄺ",
    ("ㄹ", "ㅁ"): "ㄻ",
    ("ㄹ", "ㅂ"): "ㄼ",
    ("ㄹ", "ㅅ"): "ㄽ",
    ("ㄹ", "ㅌ"): "ㄾ",
    ("ㄹ", "ㅍ"): "ㄿ",
    ("ㄹ", "ㅎ"): "ㅀ",
    ("ㅂ", "ㅅ"): "ㅄ",
}
_ALLOWED_PUNCT = set("\u3000\u00B7\u2018\u2019\u201C\u201D\u2013\u2014\u2026\u300C\u300D\u300E\u300F\uFF08\uFF09")


def _is_hangul_syllable(ch: str) -> bool:
    return "\uAC00" <= ch <= "\uD7A3"


def _is_conjoining_jamo(ch: str) -> bool:
    return "\u1100" <= ch <= "\u11FF"


def _is_compat_jamo(ch: str) -> bool:
    return "\u3131" <= ch <= "\u3163"


def _has_valid_hangul(s: str) -> bool:
    return any(_is_hangul_syllable(c) or _is_conjoining_jamo(c) for c in s)


def _has_forbidden_chars(s: str) -> bool:
    return any(c in ("/", "\\", "\0", "\x7f", "\ufffd") or ord(c) < 0x20 for c in s)


def _try_percent_decode(text: str) -> str | None:
    if "%" not in text:
        return None
    raw = unquote_to_bytes(text)
    if sum(1 for b in raw if b >= 0x80) < 2:
        return None
    try:
        decoded = raw.decode("utf-8")
    except UnicodeDecodeError:
        return None
    if decoded == text or _has_forbidden_chars(decoded):
        return None
    if any(_is_hangul_syllable(c) or _is_conjoining_jamo(c) or ord(c) >= 0x80 for c in decoded):
        return decoded
    return None


def _is_plausible_cp949(candidate: str) -> bool:
    if _has_forbidden_chars(candidate):
        return False
    hangul = 0
    non_ascii = 0
    for ch in candidate:
        if ord(ch) >= 0x80:
            non_ascii += 1
            if _is_hangul_syllable(ch):
                hangul += 1
            elif ch not in _ALLOWED_PUNCT:
                return False
    return non_ascii > 0 and hangul >= 1 and (hangul * 100 // non_ascii) >= 75


def _try_repair_mojibake(text: str) -> tuple[str, str] | None:
    if _has_valid_hangul(text):
        return None
    if sum(1 for c in text if ord(c) >= 0x80) < 2:
        return None

    for src_enc, label in (
        ("latin-1", "UTF-8/Latin-1 깨짐 복구"),
        ("cp1252", "UTF-8/CP1252 깨짐 복구"),
        ("mac_roman", "UTF-8/MacRoman 깨짐 복구"),
    ):
        try:
            decoded = text.encode(src_enc).decode("utf-8")
            if not _has_forbidden_chars(decoded):
                nfc = unicodedata.normalize("NFC", decoded)
                if _has_valid_hangul(nfc):
                    return decoded, label
        except (UnicodeEncodeError, UnicodeDecodeError):
            pass

    for src_enc, label in (
        ("latin-1", "CP949/Latin-1 깨짐 복구"),
        ("cp1252", "CP949/CP1252 깨짐 복구"),
        ("mac_roman", "CP949/MacRoman 깨짐 복구"),
    ):
        try:
            decoded = text.encode(src_enc).decode("cp949")
            if _is_plausible_cp949(decoded):
                return decoded, label
        except (UnicodeEncodeError, UnicodeDecodeError):
            pass

    return None


def _compose_compat_run(run: str) -> str | None:
    if not (any(c in _CHOSEONG for c in run) and any(c in _JUNGSEONG for c in run)):
        return None
    out: list[str] = []
    i = 0
    n = len(run)
    while i < n:
        if run[i] not in _CHOSEONG or i + 1 >= n or run[i + 1] not in _JUNGSEONG:
            return None
        cho = _CHOSEONG.index(run[i])
        jung = _JUNGSEONG.index(run[i + 1])
        i += 2
        jong = 0
        if i < n:
            next_is_vowel = (i + 1 < n) and (run[i + 1] in _JUNGSEONG)
            if not next_is_vowel:
                if i + 1 < n and (run[i], run[i + 1]) in _DOUBLE_JONG:
                    after_is_vowel = (i + 2 < n) and (run[i + 2] in _JUNGSEONG)
                    if not after_is_vowel:
                        jong = _JONGSEONG.index(_DOUBLE_JONG[(run[i], run[i + 1])])
                        i += 2
                if jong == 0 and run[i] in _JONGSEONG:
                    jong = _JONGSEONG.index(run[i])
                    i += 1
        out.append(chr(0xAC00 + (cho * 21 * 28) + (jung * 28) + jong))
    return "".join(out)


def _try_repair_compat_jamo(text: str) -> str | None:
    if not any(_is_compat_jamo(c) for c in text):
        return None
    out: list[str] = []
    i = 0
    n = len(text)
    changed = False
    while i < n:
        if _is_compat_jamo(text[i]):
            start = i
            while i < n and _is_compat_jamo(text[i]):
                i += 1
            run = text[start:i]
            composed = _compose_compat_run(run)
            if composed is not None:
                out.append(composed)
                changed = True
            else:
                out.append(run)
        else:
            out.append(text[i])
            i += 1
    return "".join(out) if changed else None


def fix_segment(segment: str) -> NameFixResult:
    if not segment or segment in (".", ".."):
        return NameFixResult(fixed=segment, changed=False, reasons=[])

    cur = segment
    reasons: list[str] = []

    if "\ufeff" in cur:
        cur = cur.replace("\ufeff", "")
        reasons.append("BOM 제거")

    decoded_url = _try_percent_decode(cur)
    if decoded_url is not None:
        cur = decoded_url
        reasons.append("URL 인코딩 복구")

    repaired = _try_repair_mojibake(cur)
    if repaired is not None:
        cur, reason = repaired
        reasons.append(reason)

    if not unicodedata.is_normalized("NFC", cur):
        nfc = unicodedata.normalize("NFC", cur)
        if nfc != cur:
            cur = nfc
            reasons.append("NFC 자소 보정")

    composed = _try_repair_compat_jamo(cur)
    if composed is not None and composed != cur:
        cur = composed
        reasons.append("호환 자모 조합")

    return NameFixResult(fixed=cur, changed=(cur != segment), reasons=reasons)


def fix_rel_path(rel_path: str) -> NameFixResult:
    trimmed = rel_path.strip("/")
    if not trimmed:
        return NameFixResult(fixed="", changed=False, reasons=[])

    fixed_parts: list[str] = []
    all_reasons: list[str] = []
    any_changed = False

    for seg in trimmed.split("/"):
        res = fix_segment(seg)
        if res.changed:
            any_changed = True
            for r in res.reasons:
                if r not in all_reasons:
                    all_reasons.append(r)
        fixed_parts.append(res.fixed)

    return NameFixResult(fixed="/".join(fixed_parts), changed=any_changed, reasons=all_reasons)


def deduplicate_dst_path(dst_rel: str, used: set[str]) -> str:
    if dst_rel not in used:
        used.add(dst_rel)
        return dst_rel

    if "/" in dst_rel:
        dir_part, file_name = dst_rel.rsplit("/", 1)
    else:
        dir_part, file_name = "", dst_rel

    if "." in file_name and not file_name.startswith("."):
        stem, ext = file_name.rsplit(".", 1)
    else:
        stem, ext = file_name, ""

    for idx in range(1, 10000):
        cand_name = f"{stem}_fixed{idx}.{ext}" if ext else f"{stem}_fixed{idx}"
        cand = f"{dir_part}/{cand_name}" if dir_part else cand_name
        if cand not in used:
            used.add(cand)
            return cand

    return dst_rel
