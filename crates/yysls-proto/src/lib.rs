pub mod attribute_stream;
pub mod buff_stream;
pub mod decoder;
pub mod encounter_stream;
pub mod identity_stream;
pub mod msgpack_dec;
pub mod wire;

#[cfg(test)]
mod tests {
    use crate::attribute_stream::{decode_salted_float64, AttrProvenance};
    use crate::decoder::LiveProtoDecoder;
    use crate::msgpack_dec::{
        damage_events_from_area_sync, decode_statistic, hp_text_evidence_from_area_sync,
        names_from_match_wrapper, DecodedStatistic, BATCH_SYNC_METHOD, BEHIT_WITHOUT_ANIM_SYNC_ID,
        HARM_TIP_SYNC_ID, MATCH_ROSTER_METHOD, SINGLE_SYNC_METHOD,
    };
    use crate::wire::{parse_rpc_body, verify_rpc_bodies_offline, GateClientMessage};
    use rmpv::Value;
    use yysls_config::rdps_policy::RdpsRuleBundle;
    use yysls_config::schema_profiles::SchemaProfilesCatalog;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn encode_field_bytes(field: u32, data: &[u8], out: &mut Vec<u8>) {
        encode_varint(((field as u64) << 3) | 2, out);
        encode_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn encode_field_varint(field: u32, val: u64, out: &mut Vec<u8>) {
        encode_varint((field as u64) << 3, out);
        encode_varint(val, out);
    }

    #[test]
    fn salted_float64_decode_exact() {
        let original = 1234.5f64;
        let salt: i64 = 0x55aa_1234_9876_fedcu64 as i64;
        let encoded = (original.to_bits() ^ (salt as u64)) as i64;
        assert_eq!(decode_salted_float64(encoded, salt).unwrap(), 1234.5);
        assert_eq!(decode_salted_float64(0, salt).unwrap(), 0.0);
    }

    #[test]
    fn wire_parser_enforces_required_fields_and_offline_verify() {
        // Method 16 = Ping (req clientid=1, entityid=2, stamp=3)
        let mut ping_ok = vec![16u8, 0];
        encode_field_bytes(1, b"cid", &mut ping_ok);
        encode_field_bytes(2, b"eid", &mut ping_ok);
        encode_field_varint(3, 999, &mut ping_ok);
        let (mi, msg, known) = parse_rpc_body(&ping_ok).unwrap();
        assert_eq!(mi, 16);
        assert!(known);
        assert!(matches!(msg, GateClientMessage::Ping { stamp: 999 }));

        // Missing stamp -> must fail
        let mut ping_bad = vec![16u8, 0];
        encode_field_bytes(1, b"cid", &mut ping_bad);
        encode_field_bytes(2, b"eid", &mut ping_bad);
        assert!(parse_rpc_body(&ping_bad).is_err());

        // Method 9 = AoiGuid (req guid=1)
        let mut aoi_guid = vec![9u8, 0];
        encode_field_varint(1, 77, &mut aoi_guid);

        let bodies: Vec<&[u8]> = vec![
            &ping_ok, &aoi_guid, &ping_ok, &aoi_guid, &ping_ok, &aoi_guid,
        ];
        let v = verify_rpc_bodies_offline(&bodies, 6);
        assert!(v.valid, "expected valid, got {:?}", v.error);
        assert_eq!(v.distinct_methods, 2);
    }

    #[test]
    fn msgpack_statistic_damage_hptip_match_roster_roundtrip() {
        // 1. Cumulative statistic
        let stat_val = Value::Array(vec![Value::Map(vec![
            (Value::String("stat_type".into()), Value::from(1)),
            (Value::String("npc_no".into()), Value::from(450012)),
            (Value::String("time_cost".into()), Value::F64(42.5)),
            (
                Value::String("statistic".into()),
                Value::Map(vec![(
                    Value::String("player-1".into()),
                    Value::Map(vec![
                        (Value::String("damage".into()), Value::from(2011822)),
                        (Value::String("heal".into()), Value::from(1000)),
                        (Value::String("absorb_dmg".into()), Value::from(500)),
                    ]),
                )]),
            ),
        ])]);
        let mut buf = Vec::new();
        rmpv::encode::write_value(&mut buf, &stat_val).unwrap();
        match decode_statistic(&buf).unwrap() {
            DecodedStatistic::Cumulative(c) => {
                assert_eq!(c.npc_no, 450012);
                assert_eq!(c.actors.len(), 1);
                assert_eq!(c.actors[0].damage, 2011822.0);
            }
            _ => panic!("expected cumulative"),
        }

        // 2. BehitWithoutAnim batch sync
        let mut inner_vec = vec![Value::from(0); 17];
        inner_vec[0] = Value::from(12345);
        inner_vec[1] = Value::from(12345);
        inner_vec[2] = Value::Binary(b"attacker-id".to_vec());
        inner_vec[3] = Value::from(101001);
        inner_vec[4] = Value::from(720021022001i64);
        inner_vec[13] = Value::from(0);
        inner_vec[14] = Value::from(4);
        let mut inner_buf = Vec::new();
        rmpv::encode::write_value(&mut inner_buf, &Value::Array(inner_vec)).unwrap();
        let batch_val = Value::Array(vec![Value::Array(vec![Value::Array(vec![
            Value::from(BEHIT_WITHOUT_ANIM_SYNC_ID),
            Value::Binary(inner_buf),
            Value::Binary(Vec::new()),
        ])])]);
        let mut batch_buf = Vec::new();
        rmpv::encode::write_value(&mut batch_buf, &batch_val).unwrap();
        let dmg = damage_events_from_area_sync(&batch_buf, Some("targethash123456"), BATCH_SYNC_METHOD);
        assert_eq!(dmg.events.len(), 1);
        assert_eq!(dmg.events[0].amount, 12345.0);
        assert_eq!(dmg.events[0].sync_sub_index, Some(0));

        // 3. Harm number-tip
        let mut tip_inner = Vec::new();
        rmpv::encode::write_value(
            &mut tip_inner,
            &Value::Array(vec![
                Value::from(555),
                Value::Binary(b"src1".to_vec()),
                Value::from(999111),
            ]),
        )
        .unwrap();
        let mut tip_outer = Vec::new();
        rmpv::encode::write_value(
            &mut tip_outer,
            &Value::Array(vec![
                Value::from(HARM_TIP_SYNC_ID),
                Value::Binary(tip_inner),
            ]),
        )
        .unwrap();
        let tips = hp_text_evidence_from_area_sync(&tip_outer, Some("tgt"), SINGLE_SYNC_METHOD);
        assert_eq!(tips.events.len(), 1);
        assert_eq!(tips.events[0]["amount"], 555.0);

        // 4. Match roster names
        let roster_val = Value::Array(vec![
            Value::from(3),
            Value::from(0),
            Value::Map(vec![(
                Value::String("players_data".into()),
                Value::Map(vec![(
                    Value::String("pid123".into()),
                    Value::Map(vec![
                        (Value::String("pid".into()), Value::String("pid123".into())),
                        (
                            Value::String("nickname".into()),
                            Value::String("剑客阿明".into()),
                        ),
                    ]),
                )]),
            )]),
        ]);
        let mut roster_buf = Vec::new();
        rmpv::encode::write_value(&mut roster_buf, &roster_val).unwrap();
        let names = names_from_match_wrapper(&roster_buf, MATCH_ROSTER_METHOD).unwrap();
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].name, "剑客阿明");
    }

    #[test]
    fn live_proto_decoder_initializes_from_0512_resources() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let root_buf = std::env::var("YYSLS_RESOURCES_ROOT")
            .ok()
            .map(std::path::PathBuf::from)
            .filter(|p| p.join("config/schema-profiles.json").is_file())
            .or_else(|| {
                [
                    manifest_dir.join("../../resources"),
                    manifest_dir.join("../../../release/YyslsLogs-0.5.12-public/resources"),
                ]
                .into_iter()
                .find(|p| p.join("config/schema-profiles.json").is_file())
            });
        let Some(root_buf) = root_buf else {
            return;
        };
        let root = root_buf.as_path();
        let cat = SchemaProfilesCatalog::load(&root.join("config/schema-profiles.json")).unwrap();
        let schema = cat.load_dictionary(root, None, None, None).unwrap();
        let bundle = RdpsRuleBundle::load_legacy(root).unwrap();
        let mut dec = LiveProtoDecoder::new(root, schema, &bundle.policy, true).unwrap();
        let mut ping = vec![16u8, 0];
        encode_field_bytes(1, b"c", &mut ping);
        encode_field_bytes(2, b"e", &mut ping);
        encode_field_varint(3, 1, &mut ping);
        let out = dec.decode_rpc_body(&ping, &AttrProvenance::default()).unwrap();
        assert_eq!(out.method_index, 16);
    }
}
