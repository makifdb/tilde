use eval_char_boundary::{preview::preview, status::status_line, title::session_title};

#[test]
fn title_keeps_as_much_as_fits() {
    assert_eq!(session_title("Oturum başlığı düzeltildiği"), "Oturum başlığı düze");
    assert_eq!(session_title(&"ğ".repeat(20)), "ğ".repeat(12));
    assert_eq!(session_title(&"語".repeat(9)), "語".repeat(8));
}

#[test]
fn every_limit_is_safe_and_kept() {
    let text = "ağ語🦀b".repeat(4);
    for max in 5..=text.len() + 1 {
        let short = preview(&text, max);
        assert!(short.len() <= max, "preview {max}: {short}");
        if text.len() > max {
            let (head, tail) = short.split_once("[...]").unwrap();
            assert!(text.starts_with(head) && text.ends_with(tail));
            assert!(short.len() + 6 >= max, "preview {max} drops too much: {short}");
        }
    }
    for width in 0..=text.len() + 1 {
        let line = status_line(&[&text], width);
        assert!(line.len() <= width && line.len() + 3 >= width.min(text.len()));
        assert!(text.starts_with(&line));
    }
}
