use serde::{Deserialize, Deserializer, Serialize};

fn lenient_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(value.as_f64())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AudioAnalysis {
    #[serde(default)]
    pub bars: Vec<TimeInterval>,
    #[serde(default)]
    pub beats: Vec<TimeInterval>,
    #[serde(default)]
    pub tatums: Vec<TimeInterval>,
    #[serde(default)]
    pub sections: Vec<Section>,
    #[serde(default)]
    pub segments: Vec<Segment>,
    #[serde(default)]
    pub sections_checked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TimeInterval {
    pub start: f64,
    pub duration: f64,
    #[serde(default)]
    pub confidence: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Section {
    pub start: f64,
    pub duration: f64,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default, deserialize_with = "lenient_f64")]
    pub tempo: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    pub tempo_confidence: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    pub key: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    pub key_confidence: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    pub mode: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    pub mode_confidence: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    pub time_signature: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    pub time_signature_confidence: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub duration: f64,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub loudness_start: f64,
    #[serde(default)]
    pub loudness_max: f64,
    #[serde(default)]
    pub loudness_max_time: f64,
    #[serde(default)]
    pub loudness_end: f64,
    #[serde(default)]
    pub pitches: Vec<f64>,
    #[serde(default)]
    pub timbre: Vec<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_spotify_analysis_payload() {
        let json = r#"{
            "bars": [{"start": 0.0, "duration": 2.0, "confidence": 0.5}],
            "beats": [{"start": 0.0, "duration": 0.5, "confidence": 0.9}],
            "tatums": [{"start": 0.0, "duration": 0.25, "confidence": 0.8}],
            "sections": [{"start": 0.0, "duration": 10.0, "confidence": 0.7}],
            "segments": [{
                "start": 0.0, "duration": 0.3, "confidence": 0.6,
                "loudness_start": -20.0, "loudness_max": -5.0,
                "loudness_max_time": 0.1, "loudness_end": 0.0,
                "pitches": [0.1, 0.2], "timbre": [1.0, 2.0]
            }]
        }"#;
        let a: AudioAnalysis = serde_json::from_str(json).unwrap();
        assert_eq!(a.beats.len(), 1);
        assert_eq!(a.segments[0].pitches, vec![0.1, 0.2]);
        assert_eq!(a.segments[0].timbre, vec![1.0, 2.0]);
    }

    #[test]
    fn tolerates_missing_optional_arrays() {
        let a: AudioAnalysis = serde_json::from_str(r#"{"beats": []}"#).unwrap();
        assert!(a.segments.is_empty());
    }

    #[test]
    fn section_details_deserialize() {
        let a: AudioAnalysis = serde_json::from_str(
            r#"{"sections":[{"start":0.0,"duration":10.0,
            "confidence":1.0,"tempo":120.5,"tempo_confidence":0.8,"key":6,"key_confidence":0.6,
            "mode":0,"mode_confidence":0.5,"time_signature":4,"time_signature_confidence":1.0}]}"#,
        )
        .unwrap();
        let s = &a.sections[0];
        assert_eq!(s.tempo, Some(120.5));
        assert_eq!(s.key, Some(6.0));
        assert_eq!(s.mode, Some(0.0));
        assert_eq!(s.time_signature, Some(4.0));
        assert!(!a.sections_checked);
    }

    #[test]
    fn section_fields_are_lenient() {
        let a: AudioAnalysis = serde_json::from_str(r#"{"beats":[{"start":0.0,"duration":0.5}],
            "segments":[{"start":0.0,"duration":0.5}],
            "sections":[{"start":0.0,"duration":10.0,"key":"5","tempo":null,"time_signature":4.0}]}"#).unwrap();
        assert_eq!(a.beats.len(), 1);
        assert_eq!(a.segments.len(), 1);
        assert_eq!(a.sections[0].key, None);
        assert_eq!(a.sections[0].tempo, None);
        assert_eq!(a.sections[0].time_signature, Some(4.0));
    }

    #[test]
    fn sections_checked_round_trips() {
        let mut a: AudioAnalysis = serde_json::from_str("{}").unwrap();
        a.sections_checked = true;
        let back: AudioAnalysis = serde_json::from_slice(&serde_json::to_vec(&a).unwrap()).unwrap();
        assert!(back.sections_checked);
    }
}
