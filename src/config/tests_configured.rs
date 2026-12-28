//! A provider a section of the user's own below `[provider]` describes: what
//! makes it one, how it is built, and what its errors name.

use super::*;

/// A configuration for a section of the user's own named `acme`: the `text`
/// below `[provider.acme]`.
fn with_sections(text: &str) -> Config {
    toml::from_str(&format!("[provider]\nkind = \"acme\"\n{text}")).unwrap()
}

/// A configuration that selects `kind` among the known ones, with `more`
/// as the rest of `[provider]`.
fn known(kind: &str, more: &str) -> Config {
    toml::from_str(&format!("[provider]\nkind = \"{kind}\"\n{more}")).unwrap()
}

/// The section of `name` as the load read it, and whether it was read at all.
fn section(cfg: &Config, name: &str) -> Option<ProviderEntry> {
    cfg.provider
        .configured
        .get(name)
        .and_then(ConfiguredSection::entry)
        .cloned()
}

// ── what makes a section a provider ──────────────────────────────────────

#[test]
fn the_name_alone_decides_the_kind() {
    // A name the program never mentions builds a provider under it on both
    // wires, and `--provider <name>` selects it. The anthropic wire needs the
    // name of the variable, which its own test asks the refusal for.
    for api in ["openai", "anthropic"] {
        let mut cfg = with_sections(&format!(
            "[provider.acme]\nmodel = \"some-model\"\nbase_url = \"https://example.invalid/v1\"\napi = \"{api}\"\napi_key_env = \"AGENT_CLI_TEST_NAME_DECIDES_KEY\"\n"
        ));
        cfg.apply_overrides(Some("acme"), None);
        assert_eq!(cfg.provider.kind, "acme");
        let configured = match cfg.resolve_kind("acme") {
            Some(ResolvedKind::Configured(configured)) => configured,
            other => panic!("{other:?}"),
        };
        assert_eq!(configured.name, "acme");
        assert_eq!(configured.model, "some-model");
        assert_eq!(configured.base_url, "https://example.invalid/v1");
        assert_eq!(
            configured.wire,
            if api == "openai" {
                Wire::OpenAi
            } else {
                Wire::Anthropic
            },
            "{api}"
        );
    }
}

#[test]
fn a_section_without_api_stays_what_it_is() {
    // Kept in extras, answered by nothing, with no effect at all.
    let mut cfg = with_sections("[provider.hintless]\nmodel = \"some-model\"\n");
    assert!(cfg.resolve_kind("acme").is_none(), "no section at all");
    assert!(
        cfg.resolve_kind("kind").is_none(),
        "the kind key is no section"
    );
    assert!(cfg.resolve_kind("hintless").is_none());
    assert!(cfg.provider_entry("hintless").is_none());
    assert!(!cfg.provider.configured.contains_key("hintless"));
    assert!(
        cfg.provider.extras.contains_key("hintless"),
        "the section stays in extras"
    );
    let err = cfg
        .try_resolve_kind("hintless")
        .expect_err("nothing answers for the name");
    let text = err.to_string();
    assert!(
        text.contains("unknown provider kind") && text.contains("[provider.hintless]"),
        "{text}"
    );
    // And nothing changes for a kind that is selected: it is not built.
    cfg.provider.kind = "hintless".to_string();
    assert!(crate::ai::build(&mut cfg, &ConfigSource::default()).is_err());
}

#[test]
fn a_name_of_something_else_stays_unknown() {
    // `kind` (a key of [provider], no section), a known kind (its section is a
    // known one), and a name that is not even a section: every message names
    // the missing section.
    let bare: Config = toml::from_str("[provider]\nkind = \"nowhere\"").unwrap();
    let err = bare.try_resolve_kind("nowhere").unwrap_err().to_string();
    assert!(
        err.contains("unknown provider kind") && err.contains("[provider.nowhere]"),
        "{err}"
    );
    let cfg = with_sections("[provider.nowhere]\nmodel = \"m\"\n");
    let err = cfg.try_resolve_kind("nowhere").unwrap_err().to_string();
    assert!(
        err.contains("unknown provider kind") && err.contains("[provider.nowhere]"),
        "{err}"
    );
}

#[test]
fn api_names_the_wire_and_the_wrong_word_is_named() {
    let cfg = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"openai\"\n",
    );
    match cfg.resolve_kind("acme") {
        Some(ResolvedKind::Configured(c)) => assert_eq!(c.wire, Wire::OpenAi),
        other => panic!("{other:?}"),
    }
    let cfg = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"anthropic\"\napi_key_env = \"AGENT_CLI_TEST_WIRE_WORD_KEY\"\n",
    );
    match cfg.resolve_kind("acme") {
        Some(ResolvedKind::Configured(c)) => assert_eq!(c.wire, Wire::Anthropic),
        other => panic!("{other:?}"),
    }
    // And the anthropic one without the name of the variable stays nothing:
    // its refusal is asked for in its own test.
    let cfg = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"anthropic\"\n",
    );
    assert!(cfg.resolve_kind("acme").is_none(), "no key, no provider");
    // A word the wires do not know is an error that names the section, the key
    // and the word: the section answers for itself, the build does not happen.
    let cfg =
        with_sections("[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"grpc\"\n");
    let err = cfg.try_resolve_kind("acme").expect_err("grpc is no wire");
    let text = err.to_string();
    assert!(
        text.contains(r#"[provider.acme] api "grpc" is not "openai" or "anthropic""#),
        "{text}"
    );
    // A word that is only spelt with caps or padded with blanks still is one.
    let padded = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"  OpenAI \"\n",
    );
    match padded.resolve_kind("acme") {
        Some(ResolvedKind::Configured(c)) => assert_eq!(c.wire, Wire::OpenAi),
        other => panic!("{other:?}"),
    }
}

// ── what from_section asks for, and what its errors say ──────────────────

#[test]
fn each_key_alone_is_asked_for_by_name() {
    // The three keys a section needs. Each is left out alone, and the error
    // names that key together with the section.
    let entries: Vec<(ProviderEntry, &str)> = (0..3)
        .map(|at| {
            let mut entry = ProviderEntry::default();
            if at != 0 {
                entry.model = Some("m".into());
            }
            if at != 1 {
                entry.base_url = Some("http://x".into());
            }
            if at != 2 {
                entry.api = Some("openai".into());
            }
            (entry, ["model", "base_url", "api"][at])
        })
        .collect();
    for (entry, key) in entries {
        let err = ConfiguredProvider::from_section("acme", &entry)
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing key"), "{err}");
        assert!(err.contains(&format!(r#"missing key "{key}""#)), "{err}");
        assert!(err.contains("[provider.acme]"), "{err}");
        // A section of another name is named when it errs.
        let err = ConfiguredProvider::from_section("other", &entry)
            .unwrap_err()
            .to_string();
        assert!(err.contains("[provider.other]"), "{err}");
    }
}

#[test]
fn no_default_of_a_known_kind_applies() {
    // A section with `api` alone is not enough: the known kinds fill their
    // models and addresses in, a configured provider refuses.
    let entry = section(
        &with_sections("[provider.acme]\napi = \"openai\"\n"),
        "acme",
    )
    .unwrap_or_default();
    let err = ConfiguredProvider::from_section("acme", &entry)
        .unwrap_err()
        .to_string();
    assert!(err.contains(r#"missing key "model""#), "{err}");
    let entry = section(
        &with_sections("[provider.acme]\napi = \"openai\"\nmodel = \"m\"\n"),
        "acme",
    )
    .unwrap_or_default();
    let err = ConfiguredProvider::from_section("acme", &entry)
        .unwrap_err()
        .to_string();
    assert!(err.contains(r#"missing key "base_url""#), "{err}");
}
#[test]
fn a_key_of_the_wrong_type_is_an_error_named_where_it_stays_quiet() {
    // A section that speaks of a provider but holds a key of the wrong type
    // stays out of the way: the key `api` is there but the section could not
    // be read, so the error comes back through `try_resolve_kind` when the
    // name is acted on, never at the load.
    let mut cfg = with_sections(
        "[provider.broken]\napi = \"openai\"\nmodel = 7\n[provider.sound]\nmodel = \"m\"\napi = \"openai\"\nbase_url = \"http://x\"\n",
    );
    let err = cfg.try_resolve_kind("broken").unwrap_err().to_string();
    assert!(err.contains("7") && err.contains("model"), "{err}");
    // It is a section of the user's own, so `resolve_kind` answers for it —
    // the sound one beside it as well.
    assert!(cfg.provider.configured.contains_key("broken"));
    assert!(
        matches!(cfg.resolve_kind("sound"), Some(ResolvedKind::Configured(_))),
        "the sound one beside it is still built"
    );
    assert!(
        crate::ai::build(&mut cfg, &ConfigSource::default()).is_err(),
        "a section that could not be read is no provider to build"
    );
}

#[test]
fn keys_of_the_section_that_matter_travel_with_it() {
    let entry = section(
        &with_sections(
            "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"openai\"\napi_key_env = \"VAR\"\ntemperature = 0.5\n",
        ),
        "acme",
    )
    .unwrap();
    let configured = ConfiguredProvider::from_section("acme", &entry).unwrap();
    assert_eq!(configured.api_key_env.as_deref(), Some("VAR"));
    assert_eq!(configured.temperature, Some(0.5));
    // An unknown key in the section has no effect and is not reported: the
    // section is read as what the program knows.
    let entry = section(
        &with_sections(
            "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"anthropic\"\nsome_other_key = 1\ntop_k = 7\n",
        ),
        "acme",
    )
    .unwrap();
    assert!(
        ConfiguredProvider::from_section("acme", &entry).is_err(),
        "the anthropic wire still needs the name of the variable, which its own test asks",
    );
    let entry = section(
        &with_sections(
            "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"anthropic\"\nsome_other_key = 1\ntop_k = 7\napi_key_env = \"AGENT_CLI_TEST_UNKNOWN_KEYS_KEY\"\n",
        ),
        "acme",
    )
    .unwrap();
    assert!(ConfiguredProvider::from_section("acme", &entry).is_ok());
}

#[test]
fn one_faulty_provider_does_not_stop_a_sound_one() {
    let both = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"openai\"\n[provider.broken]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"grpc\"\n",
    );
    let acme = both.resolve_kind("acme").unwrap();
    assert!(matches!(acme, ResolvedKind::Configured(_)));
    // A wrong word for the wire is an error only when the name is acted on.
    let err = both.try_resolve_kind("broken").expect_err("grpc");
    assert!(err.to_string().contains("grpc"), "{err}");
    // And one that could not be read at all.
    let mut mixed = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"openai\"\n[provider.broken]\napi = \"openai\"\nmodel = 7\n",
    );
    assert!(matches!(
        mixed.resolve_kind("acme"),
        Some(ResolvedKind::Configured(_))
    ));
    mixed.provider.kind = "acme".to_string();
    assert!(
        crate::ai::build(&mut mixed, &ConfigSource::default()).is_ok(),
        "the broken section keeps the sound one from being built neither"
    );
}

#[test]
fn two_configured_providers_keep_their_keys_and_addresses_apart() {
    let mut cfg = with_sections(
        "[provider.acme]\nmodel = \"m-acme\"\nbase_url = \"http://acme\"\napi = \"openai\"\napi_key_env = \"ACME_KEY\"\n[provider.zenith]\nmodel = \"m-zenith\"\nbase_url = \"http://zenith\"\napi = \"openai\"\napi_key_env = \"ZENITH_KEY\"\n",
    );
    let one = match cfg.resolve_kind("acme") {
        Some(ResolvedKind::Configured(c)) => c,
        other => panic!("{other:?}"),
    };
    let other = match cfg.resolve_kind("zenith") {
        Some(ResolvedKind::Configured(c)) => c,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        (one.model.as_str(), other.model.as_str()),
        ("m-acme", "m-zenith")
    );
    assert_eq!(
        (one.base_url.as_str(), other.base_url.as_str()),
        ("http://acme", "http://zenith")
    );
    assert_eq!(
        (one.api_key_env.as_deref(), other.api_key_env.as_deref()),
        (Some("ACME_KEY"), Some("ZENITH_KEY"))
    );
    // `--model` reaches the section of the provider it names alone.
    cfg.apply_overrides(Some("acme"), Some("from-flag"));
    assert_eq!(
        cfg.provider_entry("acme").unwrap().model.as_deref(),
        Some("from-flag")
    );
    let untouched = match cfg.resolve_kind("zenith") {
        Some(ResolvedKind::Configured(c)) => c,
        other => panic!("{other:?}"),
    };
    assert_eq!(untouched.model, "m-zenith", "the flag named the other one");
}

// ── the keys of the known kinds stay untouched ───────────────────────────

#[test]
fn a_known_name_is_known_whatever_is_below_it() {
    // A section of a known kind that is not one of the four on the table never
    // becomes a configured provider, and the name alone keeps the defaults.
    for kind in KNOWN_KINDS {
        let cfg = known(
            kind,
            &format!("[provider.\"{kind}\"]\napi_key_env = \"KEY_ENV\"\n"),
        );
        if super::builtin_defaults(kind).is_some() {
            // One of the four: the section answers as a provider built by the
            // configured construction, under the name of the kind.
            let Some(ResolvedKind::Configured(configured)) = cfg.resolve_kind(kind) else {
                panic!("{kind} is on the table: it answers as a configured provider");
            };
            assert_eq!(configured.name, *kind, "{kind}: the name is the kind");
            continue;
        }
        assert!(
            matches!(cfg.resolve_kind(kind), Some(ResolvedKind::Known(_))),
            "{kind}"
        );
    }
    // Even a known kind carrying the key `api` of a configured provider.
    let cfg = known("claude", "[provider.claude]\napi = \"openai\"\n");
    assert!(matches!(
        cfg.resolve_kind("claude"),
        Some(ResolvedKind::Known(_))
    ));
}

#[test]
fn the_defaults_of_a_kind_on_the_codex_wire_reach_their_section() {
    let mut cfg = known("strata", "");
    cfg.apply_codex_wire_defaults();
    let entry = cfg.provider_entry("strata").unwrap();
    assert_eq!(
        (entry.model.as_deref(), entry.base_url.as_deref()),
        (Some("strata"), Some("http://127.0.0.1:8080/v1")),
        "the known kinds are filled in as before"
    );
    // A configured provider has no defaults to fill in.
    let mut cfg = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://acme\"\napi = \"openai\"\n",
    );
    cfg.apply_codex_wire_defaults();
    let entry = cfg.provider_entry("acme").unwrap();
    assert_eq!(entry.model.as_deref(), Some("m"));
    assert_eq!(entry.base_url.as_deref(), Some("http://acme"));
    assert!(entry.api_key_env.is_none(), "no key is invented");
}

#[test]
fn the_overrides_reach_a_configured_providers_section() {
    let mut cfg = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://acme\"\napi = \"openai\"\ntemperature = 0.5\n",
    );
    cfg.apply_overrides(Some("acme"), Some("from-flag"));
    assert_eq!(
        cfg.provider_entry("acme").unwrap().model.as_deref(),
        Some("from-flag")
    );
    cfg.apply_persona_overrides(Some("from-persona"), Some(0.2));
    let entry = cfg.provider_entry("acme").unwrap();
    assert_eq!(entry.model.as_deref(), Some("from-persona"));
    assert_eq!(entry.temperature, Some(0.2));
}

#[test]
fn the_section_of_a_configured_provider_is_answered_and_a_nameless_one_is_not() {
    let cfg = with_sections(
        "[provider.acme]\nmodel = \"m\"\napi = \"openai\"\n[provider.hintless]\nmodel = \"m\"\n",
    );
    assert!(cfg.provider_entry("acme").is_some());
    assert!(cfg.provider_entry("hintless").is_none());
    assert!(
        cfg.provider.extras.contains_key("hintless"),
        "the hintless one is still kept in extras"
    );
}

// ── the key of a configured provider ─────────────────────────────────────

#[test]
fn an_anthropic_section_without_api_key_env_is_refused_naming_key_and_section() {
    // The `ANTHROPIC_API_KEY` default of the built-in `claude` kind must not
    // stand in for a section that names no variable: whatever the section's
    // `base_url` names would be sent the key of Anthropic's own service. With
    // the built-in variable in the environment the section is refused all the
    // same, and the refusal names the key and the section.
    std::env::set_var("ANTHROPIC_API_KEY", "the-key-of-the-builtin-kind");
    let entry = section(
        &with_sections(
            "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"anthropic\"\n",
        ),
        "acme",
    )
    .unwrap();
    let err = ConfiguredProvider::from_section("acme", &entry)
        .unwrap_err()
        .to_string();
    std::env::remove_var("ANTHROPIC_API_KEY");
    assert!(err.contains(r#"missing key "api_key_env""#), "{err}");
    assert!(err.contains("[provider.acme]"), "{err}");
    // The openai wire asks nothing: without a variable it is keyless.
    let entry = section(
        &with_sections(
            "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"openai\"\n",
        ),
        "acme",
    )
    .unwrap();
    let built = ConfiguredProvider::from_section("acme", &entry).unwrap();
    assert_eq!(built.api_key_env, None, "no variable is invented");
}

#[test]
fn a_blank_key_counts_as_not_set_for_a_configured_provider() {
    let env = "AGENT_CLI_TEST_BLANK_CONFIGURED_KEY";
    // The name of a section is no kind of the program's, so it counts a blank
    // value as not set, whichever wire it speaks: the key of a configured
    // provider is the authentication it sends.
    std::env::set_var(env, " ");
    for kind in ["acme", "any-name-of-a-section"] {
        assert_eq!(
            api_key_from_env(kind, env),
            None,
            "{kind}: a blank is no key"
        );
    }
    std::env::set_var(env, "k");
    for kind in ["acme", "any-name-of-a-section"] {
        assert_eq!(api_key_from_env(kind, env).as_deref(), Some("k"), "{kind}");
    }
    std::env::remove_var(env);
}

#[test]
fn the_kinds_that_take_a_key_as_it_is_still_do() {
    // The rule the codex kinds lived by is unchanged, and no kind that takes
    // the value as it is counts an empty one as nothing. (`llama.cpp` no
    // longer takes the value as it is: its variable is asked the way any
    // configured provider's is, and a blank in it counts as not set, as the
    // test below of the table's blank counting pins. This is the one test
    // that pinned the old behaviour of `llama.cpp`, adapted to the rule the
    // four now share; the kinds that are left were untouched by it.)
    let env = "AGENT_CLI_TEST_BLANK_PLAIN_KEY";
    std::env::set_var(env, "");
    for kind in [
        "claude",
        "codex-cli",
        "claude-cli",
        "ollama",
        "opencode",
        "opencode-go",
    ] {
        assert_eq!(
            api_key_from_env(kind, env).as_deref(),
            Some(""),
            "{kind} takes the value as it is"
        );
    }
    // The codex kinds keep counting a blank as not set, llama.cpp now among
    // them: a variable its section names is the key the authentication of the
    // request carries, and a blank in it is no key.
    for kind in ["codex", "strata", "maya", "coralbricks", "llama.cpp"] {
        assert_eq!(api_key_from_env(kind, env), None, "{kind}");
    }
    std::env::set_var(env, "k");
    for kind in ["codex", "claude", "strata"] {
        assert_eq!(api_key_from_env(kind, env).as_deref(), Some("k"), "{kind}");
    }
    std::env::remove_var(env);
}

#[test]
fn a_configured_section_round_trips_through_the_file_it_is_written_to() {
    let cfg = with_sections(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"http://x\"\napi = \"openai\"\napi_key_env = \"V\"\n",
    );
    let out = toml::to_string_pretty(&cfg).unwrap();
    // What the section says is written out again: the round trip a file takes.
    assert!(out.contains("[provider.acme]"), "{out}");
    assert!(out.contains(r#"model = "m""#), "{out}");
    assert!(out.contains(r#"base_url = "http://x""#), "{out}");
    assert!(out.contains(r#"api = "openai""#), "{out}");
    assert!(out.contains(r#"api_key_env = "V""#), "{out}");
    assert!(!out.contains("configured"), "{out}");
    // What comes back is the same configuration.
    let back: Config = toml::from_str(&out).unwrap();
    assert!(matches!(
        back.resolve_kind("acme"),
        Some(ResolvedKind::Configured(_))
    ));
}
