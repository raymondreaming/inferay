mod support;
use serde_json::{Value, json};
use support::project;

#[test]
fn deleting_first_grid_pane_compacts_rows_and_handles_the_last_pane() {
    let mut input =
        json!({"ids":["a","b","c","d"], "columns":2,"visibleColumns":2,"mode":"grid","rows":2});
    let first = inferay_presentation::dock::project(&input).unwrap();
    input["saved"] = first["saved"].clone();
    input["ids"] = json!(["b", "c", "d"]);
    let next = inferay_presentation::dock::project(&input).unwrap();
    let tree = &next["saved"]["tree"];
    assert_eq!(tree["first"]["first"]["id"], "b");
    assert_eq!(tree["first"]["second"]["id"], "c");
    assert_eq!(tree["second"]["id"], "d");
    input["saved"] = next["saved"].clone();
    input["ids"] = json!([]);
    let empty = inferay_presentation::dock::project(&input).unwrap();
    assert!(empty["tree"].is_null());
    input["saved"] = empty["saved"].clone();
    input["ids"] = json!(["new"]);
    assert_eq!(
        inferay_presentation::dock::project(&input).unwrap()["tree"]["id"],
        "new"
    );
}

#[test]
fn grid_reflows_after_out_of_order_deletions_and_additions() {
    let mut input = json!({"ids":["a","b","c","d","e","f"], "columns":3,"visibleColumns":3,"mode":"grid","rows":2});
    for ids in [
        json!(["a", "b", "c", "d", "e", "f"]),
        json!(["a", "c", "d", "e", "f"]),
        json!(["a", "c", "d", "f"]),
        json!(["a", "c", "d", "f", "g"]),
        json!(["c", "d", "f", "g"]),
    ] {
        input["ids"] = ids;
        let output = inferay_presentation::dock::project(&input).unwrap();
        input["saved"] = output["saved"].clone();
    }
    let tree = &input["saved"]["tree"];
    assert_eq!(tree["first"]["first"]["first"]["id"], "c");
    assert_eq!(tree["first"]["first"]["second"]["id"], "d");
    assert_eq!(tree["first"]["second"]["id"], "f");
    assert_eq!(tree["second"]["id"], "g");
}

#[test]
fn unchanged_membership_retains_custom_splits_and_reordering() {
    let mut input = json!({"ids":["a","b","c"],"columns":3,"visibleColumns":3});
    let initial = inferay_presentation::dock::project(&input).unwrap();
    input["saved"] = initial["saved"].clone();
    input["action"] = json!({"type":"place","source":"c","target":"a","edge":"center"});
    let reordered = inferay_presentation::dock::project(&input).unwrap();
    input["saved"] = reordered["saved"].clone();
    input["action"] = json!({"type":"resize","path":[],"ratio":0.72});
    let resized = inferay_presentation::dock::project(&input).unwrap();
    input["saved"] = resized["saved"].clone();
    input["action"] = Value::Null;
    input["ids"] = json!(["b", "a", "c"]);
    let restored = inferay_presentation::dock::project(&input).unwrap();
    assert_eq!(restored["saved"], resized["saved"]);
    assert_eq!(restored["saved"]["tree"]["ratio"], 0.72);
    assert_eq!(restored["saved"]["tree"]["first"]["first"]["id"], "c");
}

#[test]
fn nine_chats_keep_half_view_height_and_scroll_the_third_row() {
    let mut input = json!({"ids":[], "columns":3,"visibleColumns":3,"rows":3});
    // Old one-column preferences must not lock newly added chats into a stack.
    let old = inferay_presentation::dock::project(
        &json!({"ids":["1"], "columns":1,"visibleColumns":1,"rows":1}),
    )
    .unwrap();
    input["saved"] = old["saved"].clone();
    for count in 2..=9 {
        input["ids"] = json!((1..=count).map(|n| n.to_string()).collect::<Vec<_>>());
        let layout = inferay_presentation::dock::project(&input).unwrap();
        input["saved"] = layout["saved"].clone();
    }
    let layout = inferay_presentation::dock::project(&input).unwrap();
    assert_eq!(layout["canvas"]["minHeight"], "max(150.000%, 540.000px)");
    let tree = &layout["tree"];
    assert_eq!(tree["direction"], "vertical");
    for (row, first) in [
        (&tree["first"]["first"], "1"),
        (&tree["first"]["second"], "4"),
        (&tree["second"], "7"),
    ] {
        assert_eq!(row["direction"], "horizontal");
        assert_eq!(row["first"]["first"]["id"], first);
    }
    // Opening a side panel may narrow the view; closing it restores all columns.
    input["visibleColumns"] = json!(1);
    let narrow = inferay_presentation::dock::project(&input).unwrap();
    let height = narrow["canvas"]["minHeight"].as_str().unwrap();
    let percent: f64 = height
        .strip_prefix("max(")
        .unwrap()
        .split('%')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(percent >= 450., "Nine stacked chats each need half a view");
    input["saved"] = narrow["saved"].clone();
    input["visibleColumns"] = json!(3);
    assert_eq!(
        inferay_presentation::dock::project(&input).unwrap()["tree"],
        *tree
    );
}

#[test]
fn row_resizing_preserves_the_minimum_chat_height_during_preview_and_after_save() {
    let mut input = json!({"ids":["a","b"],"columns":1,"visibleColumns":1});
    let initial = inferay_presentation::dock::project(&input).unwrap();
    assert_eq!(initial["canvas"]["minHeight"], "max(100.000%, 360.000px)");
    let preview = project(
        "resizeDockSplit",
        &json!({
            "tree":initial["tree"],"path":[],"ratio":0.75
        }),
    )
    .unwrap();
    assert_eq!(preview["minHeight"], "max(200.000%, 720.000px)");
    input["saved"] = initial["saved"].clone();
    input["action"] = json!({"type":"resize","path":[],"ratio":0.75});
    let saved = inferay_presentation::dock::project(&input).unwrap();
    assert_eq!(saved["tree"], preview["tree"]);
    assert_eq!(saved["canvas"]["minHeight"], preview["minHeight"]);
}

#[test]
fn measured_chat_width_reflows_columns_and_restores_saved_layout() {
    use inferay_presentation::dock::{project, responsive_columns};
    let full = project(&json!({"ids":["a","b","c"],"columns":3})).unwrap();
    for (width, expected) in [(1000., 3), (700., 2), (450., 1), (1000., 3)] {
        let visible = responsive_columns(&json!({"width":width,"columns":3}));
        assert_eq!(visible.as_u64(), Some(expected));
        let layout = project(&json!({"ids":["a","b","c"],"columns":3,"visibleColumns":visible,"saved":full["saved"]})).unwrap();
        assert_eq!(layout["canvas"]["width"], "100%");
        assert_eq!(layout["saved"], full["saved"]);
    }
}

#[test]
fn a_pane_whose_id_changed_keeps_its_place_and_geometry() {
    // A new chat is laid out as a draft, then comes back under its session id.
    let mut input =
        json!({"ids":["chat-a","draft-1","file:/repo/a.rs"], "columns":3,"visibleColumns":3});
    let first = inferay_presentation::dock::project(&input).unwrap();
    input["saved"] = first["saved"].clone();
    input["ids"] = json!(["chat-a", "chat-b", "file:/repo/a.rs"]);
    let next = inferay_presentation::dock::project(&input).unwrap();
    let ids = |tree: &Value| -> Vec<String> {
        fn walk(tree: &Value, out: &mut Vec<String>) {
            if let Some(id) = tree["id"].as_str() {
                out.push(id.to_owned());
            }
            for side in ["first", "second"] {
                if tree[side].is_object() {
                    walk(&tree[side], out);
                }
            }
        }
        let mut out = vec![];
        walk(tree, &mut out);
        out
    };
    assert_eq!(
        ids(&next["saved"]["tree"]),
        ["chat-a", "chat-b", "file:/repo/a.rs"],
        "the file stays third"
    );
}
