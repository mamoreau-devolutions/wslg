//! The XKB keymap matching the RDP client's keyboard layout.
//!
//! Key events carry scan codes, which name keys by position, so Linux apps need the keymap of the
//! layout the user types with on Windows. The client names it with a Windows keyboard layout ID
//! (KLID) when it connects, and again in a RAIL Language IME Info PDU when the user switches.

/// The keyboard type a Japanese 106/109 keyboard reports in Client Core Data.
const KEYBOARD_TYPE_JAPANESE: u32 = 7;
/// The keyboard type a Korean keyboard reports in Client Core Data.
const KEYBOARD_TYPE_KOREAN: u32 = 8;

/// The XKB layout and variant for a Windows keyboard layout, like WSLg's Weston.
///
/// Layouts XKB has no match for fall back to `us`.
pub(crate) fn xkb_layout(layout: u32, keyboard_type: u32, keyboard_subtype: u32) -> (&'static str, &'static str) {
    let (mut xkb_layout, mut variant) = LAYOUTS
        .iter()
        .find(|(code, _, _)| *code == layout)
        .map_or(("us", ""), |(_, xkb_layout, variant)| (*xkb_layout, *variant));

    let language = layout & 0xFFFF;
    if keyboard_type == KEYBOARD_TYPE_KOREAN && language == 0x412 {
        // Type A (subtypes 0 and 3) has Hangul on right Alt and Hanja on right Ctrl; Types B and C
        // have no XKB counterpart.
        match keyboard_subtype {
            0 | 3 => variant = "kr104",
            6 => variant = "kr106",
            _ => {}
        }
    } else if keyboard_type != KEYBOARD_TYPE_JAPANESE && language == 0x411 {
        // XKB's `jp` layout expects a Japanese 106/109 keyboard.
        xkb_layout = "us";
        variant = "";
    }
    (xkb_layout, variant)
}

/// Windows keyboard layouts (KLIDs) and their XKB layout and variant, from WSLg's Weston
/// (`convert_rdp_keyboard_to_xkb_rule_names`), whose table comes from FreeRDP. Syriac, Maori and
/// Belgian (Period) use the names current XKB data has for them: Weston's `syc`, `mao` and
/// `be(oss_sundeadkeys)` no longer exist.
const LAYOUTS: &[(u32, &str, &str)] = &[
    (0x00000401, "ara", ""),             // KBD_ARABIC_101
    (0x00000405, "cz", ""),              // KBD_CZECH
    (0x00020405, "cz", "bksl"),          // KBD_CZECH_PROGRAMMERS
    (0x00010405, "cz", "qwerty"),        // KBD_CZECH_QWERTY
    (0x00000406, "dk", ""),              // KBD_DANISH
    (0x00000407, "de", ""),              // KBD_GERMAN
    (0xB0000407, "de", "neo"),           // KBD_GERMAN_NEO
    (0x00010407, "de", "qwerty"),        // KBD_GERMAN_IBM
    (0x00000408, "gr", ""),              // KBD_GREEK
    (0x00010408, "gr", "simple"),        // KBD_GREEK_220
    (0x00020408, "gr", "extended"),      // KBD_GREEK_319
    (0x00060408, "gr", "polytonic"),     // KBD_GREEK_POLYTONIC
    (0x00000409, "us", ""),              // KBD_US
    (0x00020409, "us", "intl"),          // KBD_UNITED_STATES_INTERNATIONAL
    (0x00050409, "ara", "buckwalter"),   // KBD_US_ENGLISH_TABLE_FOR_IBM_ARABIC_238_L
    (0x0000040A, "es", ""),              // KBD_SPANISH
    (0x0001040A, "es", "nodeadkeys"),    // KBD_SPANISH_VARIATION
    (0x0000040B, "fi", ""),              // KBD_FINNISH
    (0x0000040C, "fr", ""),              // KBD_FRENCH
    (0x0002040C, "fr", "bepo"),          // KBD_FRENCH_STANDARD_BEPO
    (0x0001040C, "fr", "afnor"),         // KBD_FRENCH_STANDARD_AZERTY
    (0x0000040D, "il", ""),              // KBD_HEBREW
    (0x0002040D, "il", "basic"),         // KBD_HEBREW_STANDARD
    (0x0000040E, "hu", ""),              // KBD_HUNGARIAN
    (0x0001040E, "hu", "standard"),      // KBD_HUNGARIAN_101_KEY
    (0x0000040F, "is", ""),              // KBD_ICELANDIC
    (0x00000410, "it", ""),              // KBD_ITALIAN
    (0x00010410, "it", "nodeadkeys"),    // KBD_ITALIAN_142
    (0x00000411, "jp", ""),              // KBD_JAPANESE
    (0xE0010411, "jp", ""),              // KBD_JAPANESE_INPUT_SYSTEM_MS_IME2002
    (0x00000412, "kr", ""),              // KBD_KOREAN
    (0xE0010412, "kr", "kr104"),         // KBD_KOREAN_INPUT_SYSTEM_IME_2000
    (0x00000413, "nl", ""),              // KBD_DUTCH
    (0x00000414, "no", ""),              // KBD_NORWEGIAN
    (0x00000415, "pl", ""),              // KBD_POLISH_PROGRAMMERS
    (0x00010415, "pl", "qwertz"),        // KBD_POLISH_214
    (0x00000418, "ro", ""),              // KBD_ROMANIAN
    (0x00000419, "ru", ""),              // KBD_RUSSIAN
    (0x00010419, "ru", "typewriter"),    // KBD_RUSSIAN_TYPEWRITER
    (0x0000041A, "hr", ""),              // KBD_CROATIAN
    (0x0000041B, "sk", ""),              // KBD_SLOVAK
    (0x0001041B, "sk", "qwerty"),        // KBD_SLOVAK_QWERTY
    (0x0000041D, "se", ""),              // KBD_SWEDISH
    (0x0000041E, "th", ""),              // KBD_THAI_KEDMANEE
    (0x0002041E, "th", "tis"),           // KBD_THAI_KEDMANEE_NON_SHIFTLOCK
    (0x0000041F, "tr", ""),              // KBD_TURKISH_Q
    (0x0001041F, "tr", "f"),             // KBD_TURKISH_F
    (0x00000420, "in", "urd-phonetic3"), // KBD_URDU
    (0x00000422, "ua", ""),              // KBD_UKRAINIAN
    (0x00000423, "by", ""),              // KBD_BELARUSIAN
    (0x00000424, "si", ""),              // KBD_SLOVENIAN
    (0x00000425, "ee", ""),              // KBD_ESTONIAN
    (0x00000426, "lv", ""),              // KBD_LATVIAN
    (0x00010427, "lt", ""),              // KBD_LITHUANIAN
    (0x00000427, "lt", "ibm"),           // KBD_LITHUANIAN_IBM
    (0x00000429, "ir", "pes"),           // KBD_FARSI
    (0x00050429, "af", "basic"),         // KBD_PERSIAN
    (0x0000042A, "vn", ""),              // KBD_VIETNAMESE
    (0x0000042B, "am", ""),              // KBD_ARMENIAN_EASTERN
    (0x0000042F, "mk", ""),              // KBD_FYRO_MACEDONIAN
    (0x00000437, "ge", ""),              // KBD_GEORGIAN
    (0x0000043B, "no", "smi"),           // KBD_NORWEGIAN_WITH_SAMI
    (0x0000043F, "kz", ""),              // KBD_KAZAKH
    (0x00000440, "kg", "phonetic"),      // KBD_KYRGYZ_CYRILLIC
    (0x00000444, "ru", "tt"),            // KBD_TATAR
    (0x00000445, "bd", ""),              // KBD_BENGALI
    (0x00010445, "bd", "probhat"),       // KBD_BENGALI_INSCRIPT
    (0x00000447, "in", "guj"),           // KBD_GUJARATI
    (0x00000449, "in", "tam"),           // KBD_TAMIL
    (0x0000044A, "in", "tel"),           // KBD_TELUGU
    (0x0000044B, "in", "kan"),           // KBD_KANNADA
    (0x0000044C, "in", "mal"),           // KBD_MALAYALAM
    (0x00010439, "in", ""),              // KBD_HINDI_TRADITIONAL
    (0x00000450, "mn", ""),              // KBD_MONGOLIAN_CYRILLIC
    (0x00000452, "gb", "intl"),          // KBD_UNITED_KINGDOM_EXTENDED
    (0x0000045A, "sy", "syc"),           // KBD_SYRIAC
    (0x0001045A, "sy", "syc_phonetic"),  // KBD_SYRIAC_PHONETIC
    (0x00000461, "np", ""),              // KBD_NEPALI
    (0x00000463, "af", "ps"),            // KBD_PASHTO
    (0x00000481, "nz", "mao"),           // KBD_MAORI
    (0x00000807, "ch", "de_nodeadkeys"), // KBD_SWISS_GERMAN
    (0x00000809, "gb", ""),              // KBD_UNITED_KINGDOM
    (0x0000080A, "latam", ""),           // KBD_LATIN_AMERICAN
    (0x0000080C, "be", ""),              // KBD_BELGIAN_FRENCH
    (0x00000813, "be", "oss"),           // KBD_BELGIAN_PERIOD
    (0x00000816, "pt", ""),              // KBD_PORTUGUESE
    (0x0000081A, "rs", ""),              // KBD_SERBIAN_LATIN
    (0x0000082C, "az", "cyrillic"),      // KBD_AZERI_CYRILLIC
    (0x0000083B, "se", "smi"),           // KBD_SWEDISH_WITH_SAMI
    (0x00000843, "af", "uz"),            // KBD_UZBEK_CYRILLIC
    (0x0000085D, "ca", "ike"),           // KBD_INUKTITUT_LATIN
    (0x00000C0C, "ca", "fr-legacy"),     // KBD_CANADIAN_FRENCH_LEGACY
    (0x00000C1A, "rs", ""),              // KBD_SERBIAN_CYRILLIC
    (0x00001009, "ca", ""),              // KBD_CANADIAN_FRENCH
    (0x0000100C, "ch", "fr"),            // KBD_SWISS_FRENCH
    (0x0000141A, "ba", ""),              // KBD_BOSNIAN
    (0x0000201A, "ba", "us"),            // KBD_BOSNIAN_CYRILLIC
    (0x00010409, "us", "dvorak"),        // KBD_UNITED_STATES_DVORAK
    (0x00010416, "br", "abnt2"),         // KBD_PORTUGUESE_BRAZILIAN_ABNT2
    (0x00011009, "ca", "multix"),        // KBD_CANADIAN_MULTILINGUAL_STANDARD
    (0x00011809, "ie", "CloGaelach"),    // KBD_GAELIC
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_layouts_map_to_xkb() {
        assert_eq!(xkb_layout(0x0000_0409, 4, 0), ("us", ""));
        assert_eq!(xkb_layout(0x0000_040C, 4, 0), ("fr", ""));
        assert_eq!(xkb_layout(0x0000_0407, 4, 0), ("de", ""));
        assert_eq!(xkb_layout(0x0000_1009, 4, 0), ("ca", ""));
        assert_eq!(xkb_layout(0x0001_0409, 4, 0), ("us", "dvorak"));
    }

    #[test]
    fn unknown_layouts_fall_back_to_us() {
        assert_eq!(xkb_layout(0x0000_0402, 4, 0), ("us", ""));
        assert_eq!(xkb_layout(0xDEAD_BEEF, 4, 0), ("us", ""));
    }

    #[test]
    fn japanese_layout_needs_a_japanese_keyboard() {
        assert_eq!(xkb_layout(0x0000_0411, KEYBOARD_TYPE_JAPANESE, 2), ("jp", ""));
        assert_eq!(xkb_layout(0x0000_0411, 4, 0), ("us", ""));
    }

    /// Every layout in the table compiles with the XKB data installed here, so none of them falls
    /// back to a broken keymap. Skipped without XKB data.
    #[test]
    fn every_layout_compiles() {
        use smithay::input::keyboard::xkb;

        if !std::path::Path::new("/usr/share/X11/xkb/rules/evdev").exists() {
            return;
        }
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let broken: Vec<_> = LAYOUTS
            .iter()
            .filter(|(_, layout, variant)| {
                xkb::Keymap::new_from_names(
                    &context,
                    "",
                    "pc105",
                    layout,
                    variant,
                    None,
                    xkb::KEYMAP_COMPILE_NO_FLAGS,
                )
                .is_none()
            })
            .collect();
        assert!(broken.is_empty(), "layouts XKB does not know: {broken:X?}");
    }

    #[test]
    fn korean_keyboards_pick_their_variant() {
        assert_eq!(xkb_layout(0x0000_0412, KEYBOARD_TYPE_KOREAN, 3), ("kr", "kr104"));
        assert_eq!(xkb_layout(0x0000_0412, KEYBOARD_TYPE_KOREAN, 6), ("kr", "kr106"));
    }
}
