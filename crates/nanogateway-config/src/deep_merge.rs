/// Recursively merges `override_toml` into `base_toml`.
///
/// - If both values are tables: recurse key-by-key. Keys only in base are kept,
///   keys only in override are added, keys in both are merged recursively.
/// - Otherwise (scalars, arrays, mixed types): override replaces base entirely.
///
/// This means arrays are replaced wholesale, not appended.
pub(crate) fn deep_merge(base_toml: &mut toml::Value, override_toml: toml::Value) {
    match (base_toml, override_toml) {
        (toml::Value::Table(base), toml::Value::Table(override_val)) => {
            for (key, value) in override_val {
                match base.entry(&key) {
                    toml::map::Entry::Occupied(mut entry) => {
                        deep_merge(entry.get_mut(), value);
                    }
                    toml::map::Entry::Vacant(entry) => {
                        entry.insert(value);
                    }
                }
            }
        }
        (base, override_val) => *base = override_val,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deep_merge() {
        let base_toml = r#"
            title = "base"
            version = 1
            ratio = 1.5
            enabled = true
            tags = ["a", "b"]

            [metadata]
            author = "alice"
            year = 2025

            [metadata.contact]
            email = "alice@example.com"
            phone = "111-1111"

            [servers.alpha]
            host = "alpha.example.com"
            port = 8080
            features = ["logging", "metrics"]

            [servers.alpha.limits]
            max_connections = 100
            timeout_ms = 5000

            [servers.beta]
            host = "beta.example.com"
            port = 9090
        "#;

        let override_toml = r#"
            title = "override"
            ratio = 2.5
            new_field = "added"
            tags = ["c"]

            [metadata]
            year = 2026

            [metadata.contact]
            phone = "222-2222"

            [metadata.contact.address]
            city = "San Francisco"

            [servers.alpha]
            port = 9999
            features = ["tracing"]

            [servers.alpha.limits]
            timeout_ms = 10000
            rate_limit = 50

            [servers.gamma]
            host = "gamma.example.com"
            port = 7070
        "#;

        let mut base: toml::Value = toml::from_str(base_toml).expect("valid base TOML");
        let override_val: toml::Value = toml::from_str(override_toml).expect("valid override TOML");
        deep_merge(&mut base, override_val);

        // Scalars: overridden
        assert_eq!(base["title"].as_str(), Some("override"));
        assert_eq!(base["ratio"].as_float(), Some(2.5)); // overridden

        // Scalars: kept from base when not in override
        assert_eq!(base["version"].as_integer(), Some(1));
        assert_eq!(base["enabled"].as_bool(), Some(true));

        // New top-level field added
        assert_eq!(base["new_field"].as_str(), Some("added"));

        // Arrays are replaced wholesale (not appended)
        let tags: Vec<&str> = base["tags"]
            .as_array()
            .expect("tags is array")
            .iter()
            .map(|v| v.as_str().expect("tag is string"))
            .collect();
        assert_eq!(tags, vec!["c"]);

        // Nested table: partial override
        assert_eq!(base["metadata"]["author"].as_str(), Some("alice"));
        assert_eq!(base["metadata"]["year"].as_integer(), Some(2026));

        // Deeply nested: partial override
        assert_eq!(
            base["metadata"]["contact"]["email"].as_str(),
            Some("alice@example.com")
        );
        assert_eq!(
            base["metadata"]["contact"]["phone"].as_str(),
            Some("222-2222")
        );

        // New deeply nested subtable added
        assert_eq!(
            base["metadata"]["contact"]["address"]["city"].as_str(),
            Some("San Francisco")
        );

        // Existing server: table merge (not replacement)
        assert_eq!(
            base["servers"]["alpha"]["host"].as_str(),
            Some("alpha.example.com")
        );
        assert_eq!(base["servers"]["alpha"]["port"].as_integer(), Some(9999));

        // Array inside nested table: replaced
        let features: Vec<&str> = base["servers"]["alpha"]["features"]
            .as_array()
            .expect("features is array")
            .iter()
            .map(|v| v.as_str().expect("feature is string"))
            .collect();
        assert_eq!(features, vec!["tracing"]);

        // Nested table inside nested table: partial override + new field
        assert_eq!(
            base["servers"]["alpha"]["limits"]["max_connections"].as_integer(),
            Some(100)
        );
        assert_eq!(
            base["servers"]["alpha"]["limits"]["timeout_ms"].as_integer(),
            Some(10000)
        );
        assert_eq!(
            base["servers"]["alpha"]["limits"]["rate_limit"].as_integer(),
            Some(50)
        );

        // Untouched server kept entirely
        assert_eq!(
            base["servers"]["beta"]["host"].as_str(),
            Some("beta.example.com")
        );
        assert_eq!(base["servers"]["beta"]["port"].as_integer(), Some(9090));

        // New server added
        assert_eq!(
            base["servers"]["gamma"]["host"].as_str(),
            Some("gamma.example.com")
        );
        assert_eq!(base["servers"]["gamma"]["port"].as_integer(), Some(7070));
    }
}
