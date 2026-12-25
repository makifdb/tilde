use eval_char_boundary::{preview::preview, status::status_line, title::session_title};

#[test]
fn ascii_is_cut_to_the_limit() {
    assert_eq!(session_title("fix the login redirect bug now"), "fix the login redirect b");
    assert_eq!(preview("0123456789abcdef", 11), "012[...]def");
    assert_eq!(status_line(&["main", "", "gpt"], 9), "main | gp");
}
