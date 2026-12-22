use super::*;

#[test]
fn normalize_name_matches_js_punctuation_and_whitespace() {
    assert_eq!(
        normalize_name(" PUBG：《绝地 求生》（PC）-·(服)\n"),
        "pubg绝地求生pc服"
    );
    assert_eq!(normalize_name("\u{feff}A\u{00a0}B\u{3000}"), "ab");
    assert_eq!(normalize_name("A_B,+/服"), "a_b,+/服");
    assert_eq!(normalize_name(""), "");
}

#[test]
fn choose_game_does_not_guess_ambiguous_names() {
    let candidates = [
        json!({"gameInfo":{"gameId":1,"aliasName":"PUBG 测试服"}}),
        json!({"gameInfo":{"gameId":2,"aliasName":"PUBG 手机版"}}),
    ];
    assert!(choose_game("PUBG", &candidates).is_none());
    assert_eq!(
        choose_game("PUBG 测试服", &candidates).unwrap()["gameInfo"]["gameId"],
        1
    );
    assert!(choose_game("PUBG", &[]).is_none());
}

#[test]
fn choose_game_prefers_primary_name_over_search_alias() {
    let candidates = [
        json!({"gameInfo":{"gameId":1,"aliasName":"绝地求生：测试服","aliasSearchName":"绝地求生"}}),
        json!({"gameInfo":{"gameId":2,"aliasName":"绝地求生"}}),
    ];
    assert_eq!(
        choose_game("绝地求生", &candidates).unwrap()["gameInfo"]["gameId"],
        2
    );
}

#[test]
fn choose_game_handles_aliases_and_origin_names_without_guessing_single_results() {
    let candidates = [
        json!({"gameInfo":{"gameId":1,"gameName":"游戏一","originName":"Game One","aliasSearchName":"A,第一款"}}),
        json!({"gameInfo":{"gameId":2,"gameName":"游戏二","aliasSearchName":"B,第二款"}}),
    ];
    for name in ["游戏一", "GAME-ONE", "第一款", "a"] {
        assert_eq!(
            choose_game(name, &candidates).unwrap()["gameInfo"]["gameId"],
            1
        );
    }
    assert_eq!(
        choose_game("游戏一", &candidates[..1]).unwrap(),
        candidates[0]
    );
    assert!(choose_game("不匹配", &candidates[..1]).is_none());
    let duplicate = [candidates[0].clone(), candidates[0].clone()];
    assert!(choose_game("游戏一", &duplicate).is_none());
}

#[test]
fn game_search_terms_and_aliases_handle_server_labels_without_cross_matching() {
    assert_eq!(
        game_search_terms("示例游戏国服"),
        vec!["示例游戏国服".to_owned(), "示例游戏".to_owned()]
    );
    assert_eq!(game_search_terms("示例游戏"), vec!["示例游戏".to_owned()]);
    let candidates = [
        json!({"gameInfo":{"gameId":1,"platformId":6,"aliasName":"示例游戏国际服",
                "gameName":"Example Game","aliasSearchName":"示例游戏"}}),
        json!({"gameInfo":{"gameId":2,"platformId":6,"aliasName":"示例游戏：新篇",
                "gameName":"Example Game","aliasSearchName":"示例游戏"}}),
    ];
    assert_eq!(
        choose_game("示例游戏国服", &candidates).unwrap()["gameInfo"]["gameId"],
        2
    );
    assert!(choose_game("示例游戏国服", &candidates[..1]).is_none());
}
