use encoding_rs::{Encoding, EUC_KR, MACINTOSH, WINDOWS_1252};
use std::collections::HashSet;
use unicode_normalization::{is_nfc, UnicodeNormalization};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameFixResult {
    pub fixed: String,
    pub changed: bool,
    pub reasons: Vec<&'static str>,
}

fn is_hangul_syllable(ch: char) -> bool {
    ('\u{AC00}'..='\u{D7A3}').contains(&ch)
}

fn is_conjoining_jamo(ch: char) -> bool {
    ('\u{1100}'..='\u{11FF}').contains(&ch)
}

fn is_compat_jamo(ch: char) -> bool {
    ('\u{3131}'..='\u{3163}').contains(&ch)
}

fn has_valid_hangul(s: &str) -> bool {
    s.chars().any(|c| is_hangul_syllable(c) || is_conjoining_jamo(c))
}

fn has_forbidden_path_chars(s: &str) -> bool {
    s.chars()
        .any(|c| c == '/' || c == '\\' || c == '\0' || (c as u32) < 0x20 || c == '\u{007F}' || c == '\u{FFFD}')
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 브라우저/Google Drive 다운로드에서 생긴 `%ED%95%9C%EA%B8%80` URL 퍼센트 인코딩 복구
fn try_percent_decode(input: &str) -> Option<String> {
    if !input.contains('%') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut decoded_non_ascii_bytes = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                let val = (hi << 4) | lo;
                if val >= 0x80 {
                    decoded_non_ascii_bytes += 1;
                }
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }

    // 멀티바이트 UTF-8 퍼센트 시퀀스가 실제로 존재할 때만 디코딩 (예: "50%_할인.txt"는 건드리지 않음)
    if decoded_non_ascii_bytes < 2 {
        return None;
    }

    let decoded = String::from_utf8(out).ok()?;
    if decoded == input || has_forbidden_path_chars(&decoded) {
        return None;
    }
    if decoded.chars().any(|c| is_hangul_syllable(c) || is_conjoining_jamo(c) || !c.is_ascii()) {
        Some(decoded)
    } else {
        None
    }
}

fn encode_latin1_strict(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let code = ch as u32;
        if code <= 0xFF {
            out.push(code as u8);
        } else {
            return None;
        }
    }
    Some(out)
}

fn encode_single_byte_strict(s: &str, enc: &'static Encoding) -> Option<Vec<u8>> {
    let (cow, _, had_unmappable) = enc.encode(s);
    if had_unmappable {
        return None;
    }
    Some(cow.into_owned())
}

fn is_plausible_repaired_utf8(candidate: &str) -> bool {
    if has_forbidden_path_chars(candidate) {
        return false;
    }
    let nfc: String = candidate.nfc().collect();
    nfc.chars().any(|c| is_hangul_syllable(c) || is_conjoining_jamo(c))
}

fn is_plausible_repaired_cp949(candidate: &str) -> bool {
    if has_forbidden_path_chars(candidate) {
        return false;
    }
    let mut hangul_count = 0usize;
    let mut non_ascii_total = 0usize;
    for ch in candidate.chars() {
        if !ch.is_ascii() {
            non_ascii_total += 1;
            if is_hangul_syllable(ch) {
                hangul_count += 1;
            } else if matches!(
                ch,
                '\u{3000}'
                    | '\u{00B7}'
                    | '\u{2018}'
                    | '\u{2019}'
                    | '\u{201C}'
                    | '\u{201D}'
                    | '\u{2013}'
                    | '\u{2014}'
                    | '\u{2026}'
                    | '\u{300C}'
                    | '\u{300D}'
                    | '\u{300E}'
                    | '\u{300F}'
                    | '\u{FF08}'
                    | '\u{FF09}'
            ) {
                // 한글 파일명에 자주 쓰이는 일반 문장부호는 허용
            } else {
                // 유럽어 오탐(예: résumé, Café가 엉뚱한 한자/기호로 디코딩되는 경우) 차단
                return false;
            }
        }
    }
    non_ascii_total > 0 && hangul_count >= 1 && (hangul_count * 100 / non_ascii_total) >= 75
}

fn decode_cp949_strict(bytes: &[u8]) -> Option<String> {
    let (cow, _, had_errors) = EUC_KR.decode(bytes);
    if had_errors {
        return None;
    }
    let s = cow.into_owned();
    if is_plausible_repaired_cp949(&s) {
        Some(s)
    } else {
        None
    }
}

/// Latin-1 / Windows-1252 / MacRoman으로 잘못 해석된 UTF-8 또는 CP949 한글 모지바케 복구
fn try_repair_mojibake(input: &str) -> Option<(String, &'static str)> {
    // 이미 정상 한글(완성형/조합형)이 포함되어 있으면 모지바케로 간주하지 않음
    if has_valid_hangul(input) {
        return None;
    }
    let non_ascii_count = input.chars().filter(|c| !c.is_ascii()).count();
    if non_ascii_count < 2 {
        return None;
    }

    // 1. UTF-8 바이트가 Latin-1 / CP1252 / MacRoman으로 깨진 경우 (우선순위 최상 — UTF-8 구조 검증이 매우 엄격함)
    if let Some(bytes) = encode_latin1_strict(input) {
        if let Ok(decoded) = String::from_utf8(bytes) {
            if is_plausible_repaired_utf8(&decoded) {
                return Some((decoded, "UTF-8/Latin-1 깨짐 복구"));
            }
        }
    }
    if let Some(bytes) = encode_single_byte_strict(input, WINDOWS_1252) {
        if let Ok(decoded) = String::from_utf8(bytes) {
            if is_plausible_repaired_utf8(&decoded) {
                return Some((decoded, "UTF-8/CP1252 깨짐 복구"));
            }
        }
    }
    if let Some(bytes) = encode_single_byte_strict(input, MACINTOSH) {
        if let Ok(decoded) = String::from_utf8(bytes) {
            if is_plausible_repaired_utf8(&decoded) {
                return Some((decoded, "UTF-8/MacRoman 깨짐 복구"));
            }
        }
    }

    // 2. CP949(EUC-KR) 바이트가 Latin-1 / CP1252 / MacRoman(macOS 보관함 유틸리티)으로 깨진 경우
    if let Some(bytes) = encode_latin1_strict(input) {
        if let Some(decoded) = decode_cp949_strict(&bytes) {
            return Some((decoded, "CP949/Latin-1 깨짐 복구"));
        }
    }
    if let Some(bytes) = encode_single_byte_strict(input, WINDOWS_1252) {
        if let Some(decoded) = decode_cp949_strict(&bytes) {
            return Some((decoded, "CP949/CP1252 깨짐 복구"));
        }
    }
    if let Some(bytes) = encode_single_byte_strict(input, MACINTOSH) {
        if let Some(decoded) = decode_cp949_strict(&bytes) {
            return Some((decoded, "CP949/MacRoman 깨짐 복구"));
        }
    }

    None
}

fn compat_to_choseong(c: char) -> Option<u32> {
    const TABLE: [char; 19] = [
        'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ',
        'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ',
    ];
    TABLE.iter().position(|&x| x == c).map(|i| i as u32)
}

fn compat_to_jungseong(c: char) -> Option<u32> {
    const TABLE: [char; 21] = [
        'ㅏ', 'ㅐ', 'ㅑ', 'ㅒ', 'ㅓ', 'ㅔ', 'ㅕ', 'ㅖ', 'ㅗ', 'ㅘ', 'ㅙ', 'ㅚ', 'ㅛ', 'ㅜ', 'ㅝ',
        'ㅞ', 'ㅟ', 'ㅠ', 'ㅡ', 'ㅢ', 'ㅣ',
    ];
    TABLE.iter().position(|&x| x == c).map(|i| i as u32)
}

fn compat_to_jongseong(c: char) -> Option<u32> {
    const TABLE: [char; 27] = [
        'ㄱ', 'ㄲ', 'ㄳ', 'ㄴ', 'ㄵ', 'ㄶ', 'ㄷ', 'ㄹ', 'ㄺ', 'ㄻ', 'ㄼ', 'ㄽ', 'ㄾ', 'ㄿ', 'ㅀ',
        'ㅁ', 'ㅂ', 'ㅄ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ',
    ];
    TABLE.iter().position(|&x| x == c).map(|i| (i + 1) as u32)
}

fn combine_jongseong(a: char, b: char) -> Option<char> {
    match (a, b) {
        ('ㄱ', 'ㅅ') => Some('ㄳ'),
        ('ㄴ', 'ㅈ') => Some('ㄵ'),
        ('ㄴ', 'ㅎ') => Some('ㄶ'),
        ('ㄹ', 'ㄱ') => Some('ㄺ'),
        ('ㄹ', 'ㅁ') => Some('ㄻ'),
        ('ㄹ', 'ㅂ') => Some('ㄼ'),
        ('ㄹ', 'ㅅ') => Some('ㄽ'),
        ('ㄹ', 'ㅌ') => Some('ㄾ'),
        ('ㄹ', 'ㅍ') => Some('ㄿ'),
        ('ㄹ', 'ㅎ') => Some('ㅀ'),
        ('ㅂ', 'ㅅ') => Some('ㅄ'),
        _ => None,
    }
}

/// 호환 자모(U+3131..U+3163)가 음절 단위로 완전히 파싱되는 경우에만 한글 완성형으로 재조합
/// ("ㅋㅋㅋ", "ㅎㅎ", "ㅠㅠ" 같은 의도적 단독 자모는 절대 건드리지 않음)
fn try_compose_compat_jamo_run(run: &[char]) -> Option<String> {
    let has_c = run.iter().any(|&c| compat_to_choseong(c).is_some());
    let has_v = run.iter().any(|&c| compat_to_jungseong(c).is_some());
    if !has_c || !has_v {
        return None;
    }

    let mut out = String::new();
    let mut i = 0;
    while i < run.len() {
        let cho = compat_to_choseong(run[i])?;
        if i + 1 >= run.len() {
            return None;
        }
        let jung = compat_to_jungseong(run[i + 1])?;
        i += 2;

        let mut jong = 0u32;
        if i < run.len() {
            let next_is_vowel = i + 1 < run.len() && compat_to_jungseong(run[i + 1]).is_some();
            if !next_is_vowel {
                // 겹받침 여부 확인 (그 다음 글자가 모음이면 뒤 자음은 다음 음절 초성으로 남김)
                if i + 1 < run.len() {
                    if let Some(combined) = combine_jongseong(run[i], run[i + 1]) {
                        let after_is_vowel =
                            i + 2 < run.len() && compat_to_jungseong(run[i + 2]).is_some();
                        if !after_is_vowel {
                            if let Some(j) = compat_to_jongseong(combined) {
                                jong = j;
                                i += 2;
                            }
                        }
                    }
                }
                if jong == 0 {
                    if let Some(j) = compat_to_jongseong(run[i]) {
                        jong = j;
                        i += 1;
                    }
                }
            }
        }

        let code = 0xAC00 + (cho * 21 * 28) + (jung * 28) + jong;
        let ch = char::from_u32(code)?;
        out.push(ch);
    }

    Some(out)
}

fn try_repair_compat_jamo(input: &str) -> Option<String> {
    if !input.chars().any(is_compat_jamo) {
        return None;
    }
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut changed = false;

    while i < chars.len() {
        if is_compat_jamo(chars[i]) {
            let start = i;
            while i < chars.len() && is_compat_jamo(chars[i]) {
                i += 1;
            }
            let run = &chars[start..i];
            if let Some(composed) = try_compose_compat_jamo_run(run) {
                out.push_str(&composed);
                changed = true;
            } else {
                for &c in run {
                    out.push(c);
                }
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }

    if changed {
        Some(out)
    } else {
        None
    }
}

/// 단일 파일명/폴더명 세그먼트 보정
pub fn fix_segment(segment: &str) -> NameFixResult {
    if segment.is_empty() || segment == "." || segment == ".." {
        return NameFixResult {
            fixed: segment.to_string(),
            changed: false,
            reasons: Vec::new(),
        };
    }

    let mut cur = segment.to_string();
    let mut reasons: Vec<&'static str> = Vec::new();

    // 1. 숨겨진 BOM(\u{FEFF}) 제거
    if cur.contains('\u{FEFF}') {
        cur = cur.replace('\u{FEFF}', "");
        reasons.push("BOM 제거");
    }

    // 2. URL 퍼센트 인코딩 복구 (%ED%95%9C...)
    if let Some(decoded) = try_percent_decode(&cur) {
        cur = decoded;
        reasons.push("URL 인코딩 복구");
    }

    // 3. 인코딩 모지바케 복구 (UTF-8/CP949 <-> Latin-1/CP1252/MacRoman)
    if let Some((repaired, reason)) = try_repair_mojibake(&cur) {
        cur = repaired;
        reasons.push(reason);
    }

    // 4. macOS NFD 자소 분리 -> 표준 유니코드 NFC 정규화
    if !is_nfc(&cur) {
        let nfc: String = cur.nfc().collect();
        if nfc != cur {
            cur = nfc;
            reasons.push("NFC 자소 보정");
        }
    }

    // 5. 깨진 호환 자모(ㅎㅏㄴㄱㅡㄹ) 안전 재조합 ("ㅋㅋㅋ" 등은 유지)
    if let Some(composed) = try_repair_compat_jamo(&cur) {
        if composed != cur {
            cur = composed;
            reasons.push("호환 자모 조합");
        }
    }

    let changed = cur != segment;
    NameFixResult {
        fixed: cur,
        changed,
        reasons,
    }
}

/// 상대 경로(`폴더/하위폴더/파일명.ext`)의 모든 세그먼트를 보정
pub fn fix_rel_path(rel_path: &str) -> NameFixResult {
    let trimmed = rel_path.trim_matches('/');
    if trimmed.is_empty() {
        return NameFixResult {
            fixed: String::new(),
            changed: false,
            reasons: Vec::new(),
        };
    }

    let mut fixed_parts = Vec::new();
    let mut all_reasons: Vec<&'static str> = Vec::new();
    let mut any_changed = false;

    for seg in trimmed.split('/') {
        let res = fix_segment(seg);
        if res.changed {
            any_changed = true;
            for r in res.reasons {
                if !all_reasons.contains(&r) {
                    all_reasons.push(r);
                }
            }
        }
        fixed_parts.push(res.fixed);
    }

    NameFixResult {
        fixed: fixed_parts.join("/"),
        changed: any_changed,
        reasons: all_reasons,
    }
}

/// R2-BUG-2: 보정 결과 또는 macOS APFS(로컬 브리지) 대소문자·NFD/NFC 차이로 인해
/// 서로 다른 파일(`Report.txt` vs `report.txt`)이 같은 파일을 덮어쓰고 유실되는 문제를 방지합니다.
pub fn deduplicate_dst_path_ex(
    dst_rel: &str,
    used_keys: &mut HashSet<String>,
    case_insensitive: bool,
) -> String {
    let make_key = |p: &str| -> String {
        let nfc: String = p.nfc().collect();
        if case_insensitive {
            nfc.to_lowercase()
        } else {
            nfc
        }
    };
    if used_keys.insert(make_key(dst_rel)) {
        return dst_rel.to_string();
    }

    let (dir, file_name) = match dst_rel.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, dst_rel),
    };
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (file_name, None),
    };

    for idx in 1..10000 {
        let candidate_name = match ext {
            Some(e) => format!("{stem}_fixed{idx}.{e}"),
            None => format!("{stem}_fixed{idx}"),
        };
        let candidate = match dir {
            Some(d) => format!("{d}/{candidate_name}"),
            None => candidate_name,
        };
        if used_keys.insert(make_key(&candidate)) {
            return candidate;
        }
    }

    dst_rel.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_normalization::UnicodeNormalization;

    #[test]
    fn test_nfd_to_nfc_hangul() {
        let nfd: String = "한글_자소분리_테스트.txt".nfd().collect();
        assert!(!is_nfc(&nfd));
        let res = fix_segment(&nfd);
        assert!(res.changed);
        assert_eq!(res.fixed, "한글_자소분리_테스트.txt");
        assert!(is_nfc(&res.fixed));
    }

    #[test]
    fn test_cp949_latin1_mojibake() {
        let res = fix_segment("ÇÑ±Û_À©µµ¿ìÁý_±úÁü.txt");
        assert!(res.changed);
        assert_eq!(res.fixed, "한글_윈도우집_깨짐.txt");
    }

    #[test]
    fn test_utf8_cp1252_mojibake() {
        let res = fix_segment("í•œê¸€_ë³´ê³\u{00a0}ì„œ.txt");
        assert!(res.changed);
        assert_eq!(res.fixed, "한글_보고서.txt");
    }

    #[test]
    fn test_utf8_latin1_mojibake() {
        let res = fix_segment("í\u{0095}\u{009c}ê¸\u{0080}_ë\u{009d}¼í\u{008b}´1.txt");
        assert!(res.changed);
        assert_eq!(res.fixed, "한글_라틴1.txt");
    }

    #[test]
    fn test_cp949_macroman_mojibake() {
        // macOS 보관함 유틸리티가 윈도우 CP949 ZIP을 MacRoman으로 풀 때 생기는 대표 깨짐
        let (cp949_bytes, _, _) = EUC_KR.encode("한글_보고서.txt");
        let (macroman_broken, _, _) = MACINTOSH.decode(&cp949_bytes);
        let res = fix_segment(&macroman_broken);
        assert!(res.changed);
        assert_eq!(res.fixed, "한글_보고서.txt");
    }

    #[test]
    fn test_url_percent_encoded_korean() {
        let res = fix_segment("%ED%95%9C%EA%B8%80_%EA%B5%AC%EA%B8%80%EB%8B%A4%EC%9A%B4%EB%A1%9C%EB%93%9C.txt");
        assert!(res.changed);
        assert_eq!(res.fixed, "한글_구글다운로드.txt");
    }

    #[test]
    fn test_compat_jamo_recomposition_and_slang_safe() {
        let broken = fix_segment("ㅎㅏㄴㄱㅡㄹ_ㅂㅗㄱㅗㅅㅓ.pdf");
        assert!(broken.changed);
        assert_eq!(broken.fixed, "한글_보고서.pdf");

        let slang = fix_segment("ㅋㅋㅋ_메모_ㅠㅠ.txt");
        assert!(!slang.changed);
        assert_eq!(slang.fixed, "ㅋㅋㅋ_메모_ㅠㅠ.txt");
    }

    #[test]
    fn test_no_false_positives_on_normal_and_european_names() {
        for safe in [
            "한글_정상_보고서.txt",
            "Café_Über_naïve.pdf",
            "résumé_2026.docx",
            "할인_50%_이벤트.png",
            "README.md",
        ] {
            let res = fix_segment(safe);
            assert!(!res.changed, "Should not alter {safe}, got {}", res.fixed);
            assert_eq!(res.fixed, safe);
        }
    }

    #[test]
    fn test_nested_rel_path_and_dedup() {
        let nfd_dir: String = "보고서폴더".nfd().collect();
        let path = format!("{nfd_dir}/%ED%95%9C%EA%B8%80.txt");
        let res = fix_rel_path(&path);
        assert!(res.changed);
        assert_eq!(res.fixed, "보고서폴더/한글.txt");

        let mut used = HashSet::new();
        assert_eq!(deduplicate_dst_path_ex("보고서폴더/한글.txt", &mut used, false), "보고서폴더/한글.txt");
        assert_eq!(deduplicate_dst_path_ex("보고서폴더/한글.txt", &mut used, false), "보고서폴더/한글_fixed1.txt");

        // R2-BUG-2: APFS(case-insensitive + NFC) 대상에서는 Report.txt와 report.txt가 충돌하지 않도록 자동 분리
        let mut apfs_used = HashSet::new();
        assert_eq!(
            deduplicate_dst_path_ex("folder/Report.txt", &mut apfs_used, true),
            "folder/Report.txt"
        );
        assert_eq!(
            deduplicate_dst_path_ex("folder/report.txt", &mut apfs_used, true),
            "folder/report_fixed1.txt"
        );
    }
}
