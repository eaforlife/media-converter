use crate::media::Stream;

pub(super) fn language_name(code: &str) -> &str {
    let canonical = match code {
        "en" => "eng",
        "ko" => "kor",
        "ja" => "jpn",
        "fr" | "fre" => "fra",
        "de" | "ger" => "deu",
        "zh" | "chi" => "zho",
        "es" => "spa",
        "it" => "ita",
        "pt" => "por",
        "ru" => "rus",
        "ar" => "ara",
        "hi" => "hin",
        "th" => "tha",
        "vi" => "vie",
        "nl" | "dut" => "nld",
        "cs" | "cze" => "ces",
        "el" | "gre" => "ell",
        "ms" | "may" => "msa",
        "sk" | "slo" => "slk",
        "" => "und",
        code => code,
    };
    LANGUAGES
        .iter()
        .find(|(candidate, _)| *candidate == canonical)
        .map_or("Unknown language", |(_, name)| *name)
}

pub(super) fn audio_description(stream: &Stream) -> String {
    let codec = match stream.codec.as_str() {
        "aac" => "AAC".into(),
        "opus" => "Opus".into(),
        "truehd" => "Dolby TrueHD".into(),
        "eac3" => "Dolby Digital+".into(),
        "ac3" => "Dolby Digital".into(),
        "dts" if stream.profile.to_ascii_lowercase().contains("ma") => "DTS-HD Master Audio".into(),
        "dts" if stream.profile.to_ascii_lowercase().contains("hd") => "DTS-HD".into(),
        "dts" => "DTS".into(),
        "alac" => "Apple Lossless".into(),
        codec => codec.to_uppercase(),
    };
    let text = format!(
        "{} {} {}",
        stream.profile,
        stream.tags.values().cloned().collect::<Vec<_>>().join(" "),
        serde_json::to_string(&stream.side_data_list).unwrap_or_default()
    )
    .to_ascii_lowercase();
    let atmos = if text.contains("atmos")
        || text.contains("joint object")
        || text.split_whitespace().any(|word| word == "joc")
    {
        " · Dolby Atmos"
    } else {
        ""
    };
    let channels = match stream.channels {
        1 => "Mono".into(),
        2 => "Stereo".into(),
        6 => "5.1 Surround".into(),
        8 => "7.1 Surround".into(),
        0 => "Unknown channel layout".into(),
        channels => format!("{channels} channels"),
    };
    format!(
        "Codec: {codec}{atmos} · {channels} · {} ({})",
        language_name(stream.language()),
        stream.language()
    )
}

pub(super) fn subtitle_description(stream: &Stream) -> String {
    let codec = match stream.codec.as_str() {
        "subrip" | "srt" => "SubRip".into(),
        "webvtt" => "WebVTT".into(),
        "mov_text" => "MOV_TEXT".into(),
        "hdmv_pgs_subtitle" => "PGS".into(),
        "dvd_subtitle" => "VobSub".into(),
        other => other.to_uppercase(),
    };
    format!(
        "{codec} · {} ({})",
        language_name(stream.language()),
        stream.language()
    )
}

pub(super) const LANGUAGES: &[(&str, &str)] = &[
    ("und", "Undefined"),
    ("eng", "English"),
    ("ara", "Arabic"),
    ("bul", "Bulgarian"),
    ("zho", "Chinese"),
    ("ces", "Czech"),
    ("dan", "Danish"),
    ("nld", "Dutch"),
    ("est", "Estonian"),
    ("fin", "Finnish"),
    ("fra", "French"),
    ("deu", "German"),
    ("ell", "Greek"),
    ("heb", "Hebrew"),
    ("hin", "Hindi"),
    ("hun", "Hungarian"),
    ("ind", "Indonesian"),
    ("ita", "Italian"),
    ("jpn", "Japanese"),
    ("kor", "Korean"),
    ("lav", "Latvian"),
    ("lit", "Lithuanian"),
    ("msa", "Malay"),
    ("nor", "Norwegian"),
    ("pol", "Polish"),
    ("por", "Portuguese"),
    ("ron", "Romanian"),
    ("rus", "Russian"),
    ("slk", "Slovak"),
    ("slv", "Slovenian"),
    ("spa", "Spanish"),
    ("swe", "Swedish"),
    ("tam", "Tamil"),
    ("tel", "Telugu"),
    ("tha", "Thai"),
    ("tur", "Turkish"),
    ("ukr", "Ukrainian"),
    ("vie", "Vietnamese"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_descriptions_distinguish_codec_layout_language_and_atmos() {
        let stream: Stream = serde_json::from_value(serde_json::json!({
            "index": 1, "codec_type": "audio", "codec_name": "eac3", "channels": 6,
            "tags": {"language": "kor", "title": "Dolby Atmos"},
        }))
        .unwrap();
        assert_eq!(
            audio_description(&stream),
            "Codec: Dolby Digital+ · Dolby Atmos · 5.1 Surround · Korean (kor)"
        );
        let subtitle: Stream = serde_json::from_value(serde_json::json!({
            "index": 2, "codec_type": "subtitle", "codec_name": "subrip", "tags": {"language": "eng"},
        })).unwrap();
        assert_eq!(subtitle_description(&subtitle), "SubRip · English (eng)");
        assert_eq!(language_name("und"), "Undefined");
    }
}
