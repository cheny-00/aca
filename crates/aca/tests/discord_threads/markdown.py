# The pure functions in aca.discord's aca_discord.py: the markdown a session's reply is sent to Discord in, how a long one
# is cut into messages, how a screen is cleaned, what typing answers. Run by discord_threads/bot/markdown.rs as
# `python3 -B markdown.py PLUGIN_DIR` (no bytecode is written next to the plugin); Python 3.8 or later
import os
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
plugin = sys.argv.pop(1)
os.environ["ACA_BIN"] = "/bin/false"
os.environ["ACA_PLUGIN_STATE_DIR"] = tempfile.mkdtemp()
os.environ["ACA_LANG"] = "zh"
sys.path.insert(0, plugin)
import aca_discord as h  # noqa: E402


def paired(part):
    # Every code block in it closed
    return h.open_fences(part.split("\n"))[-1] == ""


class Markdown(unittest.TestCase):
    def test_a_table_becomes_a_list_with_every_cells_words(self):
        table = "\n".join([
            "看了三个:",
            "| 名称 | 状态 | 说明 |",
            "|---|:---:|---|",
            "| a | ok | 第一个 |",
            "| **b** |  | 有 `x\\|y` |",
            "",
            "完。",
        ])
        self.assertEqual(h.discord_md(table), "\n".join([
            "看了三个:",
            "- **a** · 状态: ok · 说明: 第一个",
            "- **b** · 说明: 有 `x|y`",
            "",
            "完。",
        ]))
        # Two columns: the other cell alone; no pipes outside; a header alone keeps its words
        self.assertEqual(h.discord_md("键 | 值\n--- | ---\nport | 8080\n空 |"), "- **port**: 8080\n- **空**")
        self.assertEqual(h.discord_md("| x | y | z |\n|---|---|---|"), "- **x** · y · z")
        # A break inside a cell: the item goes on, indented
        self.assertEqual(h.discord_md("| a | b |\n|-|-|\n| 1 | 一<br>二 |"), "- **1**: 一\n  二")

    def test_a_first_cell_with_bold_of_its_own_is_not_wrapped_again(self):
        table = "| 项 | 结果 |\n|---|---|\n| **K2 · Sakana** (`Qwen3-4B`) | 不可用 |\n| **P6** | 胜出 |"
        self.assertEqual(h.discord_md(table), "- **K2 · Sakana** (`Qwen3-4B`): 不可用\n- **P6**: 胜出")
        # Three columns or more, the same
        table = "| 项 | 结果 | 备注 |\n|---|---|---|\n| **K2** (`4B`) | 不可用 | 慢 |\n| 普通 | 胜出 | |"
        self.assertEqual(h.discord_md(table), "- **K2** (`4B`) · 结果: 不可用 · 备注: 慢\n- **普通** · 结果: 胜出")

    def test_blank_lines_outside_code_blocks_fold_into_one(self):
        text = "结论在下面。\n\n---\n\n### 一、结果\n- a\n\n\n\n```\nx\n\n\n\ny\n```"
        self.assertEqual(h.discord_md(text), "结论在下面。\n\n### 一、结果\n- a\n\n```\nx\n\n\n\ny\n```")
        # None at the start or the end, lines of spaces counted as blank; a code block left open keeps its own
        self.assertEqual(h.discord_md("\n\n  \n开头\n \n\n结尾\n\n\n"), "开头\n\n结尾")
        self.assertEqual(h.discord_md("看:\n\n\n```\na\n\n\n"), "看:\n\n```\na\n\n\n")

    def test_a_code_blocks_inside_is_left_as_it_is(self):
        code = "```md\n| a | b |\n|---|---|\n| 1 | 2 |\n#### 不是标题\n---\n- [ ] x<br>\n```"
        self.assertEqual(h.discord_md(code), code)
        # ~~~ too, and inline code keeps its <br>
        self.assertEqual(h.discord_md("~~~\n| a | b |\n|-|-|\n~~~"), "~~~\n| a | b |\n|-|-|\n~~~")
        self.assertEqual(h.discord_md("写 `<br>` 换行<br>好"), "写 `<br>` 换行\n好")

    def test_deep_headings_rules_task_boxes_and_breaks(self):
        self.assertEqual(h.discord_md("# 一\n## 二\n### 三\n#### 四 ####\n###### 六"), "# 一\n## 二\n### 三\n**四**\n**六**")
        self.assertEqual(h.discord_md("上\n---\n中\n***\n_ _ _\n下"), "上\n\n中\n\n下")
        self.assertEqual(h.discord_md("- [ ] 未做\n- [x] 做了\n1. [X] 也做了"), "- ☐ 未做\n- ☑ 做了\n1. ☑ 也做了")
        self.assertEqual(h.discord_md("一<br>二<BR/>三"), "一\n二\n三")

    def test_the_mark_goes_on_a_line_of_its_own_before_a_block(self):
        for body in ("## 标题\n内容", "- 一\n- 二", "> 引用", "```\ncode\n```", "1. 第一", "-# 小字"):
            self.assertEqual(h.marked("✓ ", body), "✓\n" + body)
        self.assertEqual(h.marked("? <@42> ", "## 选哪个"), "? <@42>\n## 选哪个")
        self.assertEqual(h.marked("✓ ", "改好了"), "✓ 改好了")
        self.assertEqual(h.marked("✓ ", "-5 度"), "✓ -5 度")
        self.assertEqual(h.marked("", "## 标题"), "## 标题")

    def test_a_long_reply_is_cut_at_blank_lines_then_line_breaks(self):
        para = lambda c: (c * 70 + "\n") * 10
        text = para("a") + "\n" + para("b") + "\n" + para("c")
        parts = h.split_message(text, 2000)
        self.assertEqual(len(parts), 2)
        self.assertTrue(all(len(p) <= 2000 for p in parts))
        self.assertTrue(parts[0].endswith("b" * 70) and parts[1].startswith("c" * 70), parts)
        # One line longer than a message: cut inside it
        self.assertEqual([len(p) for p in h.split_message("x" * 4500)], [2000, 2000, 500])

    def test_a_code_block_cut_in_two_is_closed_and_opened_again(self):
        code = lambda lines: "```py\n" + "".join(f"x = {n:04}  # {'z' * 40}\n" for n in range(lines)) + "```\n"
        # 3000 characters, a code block from 1200 to past 2000: two parts, cut before the block (in the second half)
        head = "说明\n" + "字" * 1190 + "\n"
        text = head + code(32) + "尾" * (3000 - len(head) - len(code(32)))
        self.assertEqual(len(text), 3000)
        parts = h.split_message(text, 2000)
        self.assertEqual(len(parts), 2, [len(p) for p in parts])
        self.assertTrue(all(len(p) <= 2000 and paired(p) for p in parts), parts)
        self.assertEqual((parts[0], parts[1][:6]), (head.rstrip("\n"), "```py\n"))
        # A code block from 600 to 2800: no line break outside it in the second half, so cut inside it; the block closed at
        # the end of the first part, opened again with its language at the start of the second
        head = "说明\n" + "字" * 595 + "\n"
        text = head + code(42) + "尾" * (3000 - len(head) - len(code(42)))
        self.assertEqual(len(text), 3000)
        parts = h.split_message(text, 2000)
        self.assertEqual(len(parts), 2, [len(p) for p in parts])
        self.assertTrue(all(len(p) <= 2000 and paired(p) for p in parts), parts)
        self.assertTrue(parts[0].startswith(head) and parts[0].endswith("\n```") and parts[1].startswith("```py\nx = "), parts)
        # Nothing lost or added but the fences
        joined = parts[0][:-len("\n```")] + "\n" + parts[1][len("```py\n"):]
        self.assertEqual(joined, text)
        # A blank line before the block in the second half is taken instead
        text = "前" * 1100 + "\n\n" + "```\n" + "y\n" * 600 + "```"
        parts = h.split_message(text, 2000)
        self.assertEqual(parts[0], "前" * 1100)
        self.assertTrue(parts[1].startswith("```\n") and all(paired(p) for p in parts), parts)
        # Left open at the end (a reply cut at 4000): closed
        self.assertEqual(h.split_message("```\nopen"), ["```\nopen\n```"])

    def test_clip_and_quote_keep_code_blocks_closed(self):
        self.assertEqual(h.clip("短", 10), "短")
        cut = h.clip("```\n" + "a" * 50, 20)
        self.assertTrue(len(cut) <= 20 and paired(cut) and "…" in cut, cut)
        q = h.quoted("第一行\n第二行" + "长" * 700, 600)
        self.assertEqual((len(q), q.startswith("> 第一行\n> 第二行长"), q.endswith("长…")), (600, True, True))


class Screen(unittest.TestCase):
    def test_rules_are_shortened_ends_trimmed_and_blank_lines_folded(self):
        screen = "\n\n" + "─" * 300 + "\n" + "━" * 21 + "  \n" + "═" * 20 + "\n文字   \n\n\n\n下面\n" + "─" * 5 + "x" + "─" * 30
        self.assertEqual(h.clean_screen(screen), "\n".join(["─" * 20, "━" * 20, "═" * 20, "文字", "", "下面", "─" * 5 + "x" + "─" * 20]))
        block = h.code_block("─" * 300 + "   \n❯ ")
        self.assertEqual(block, "```\n" + "─" * 20 + "\n❯\n```")


class Due(unittest.TestCase):
    def test_which_known_threads_are_archived(self):
        import time
        now = time.time()
        snow = lambda ago: str(int((now - ago) * 1000 - 1420070400000) << 22)
        lay = {"groups": [], "routers": {}, "scratch": "", "projects": {}}
        rows, listed, open_now = [], {}, {}
        for n, (state, active_ago, said_ago) in enumerate([
            ("idle", 3 * 3600, 3 * 3600), ("unread", 3 * 3600, 3 * 3600), ("idle", 3600, 3 * 3600), ("unread", 3 * 3600, 600),
            ("running", 3 * 3600, 3 * 3600), ("ask", 3 * 3600, 3 * 3600), ("error", 3 * 3600, 3 * 3600),
            ("stopped", 0, 0), ("archived", 0, 0), ("removed", 0, 0),
        ]):
            session, thread = f"s{n}", str(5000 + n)
            rows.append((session, thread, state, session))
            if state not in ("archived", "removed"):
                listed[session] = {"id": session, "state": state, "active": now - active_ago}
            open_now[thread] = {"id": thread, "last_message_id": snow(said_ago)}
        self.assertEqual([r[0] for r in h.due(rows, listed, open_now, lay)], ["s0", "s1", "s7", "s8", "s9"])


class Typed(unittest.TestCase):
    choice = {"ask_kind": "choice", "ask_opts": ["A", "B", "C", "D"], "ask_multi": False}

    def test_an_options_number_at_the_start_answers_a_single_choice(self):
        for words, want in [("1", ("1", False)), ("2。", ("2", False)), (" 3. ", ("3", False)),
                            ("1可以,然后desk应该也可以自己做一些决定", ("1", True)), ("2,然后…", ("2", True)), ("3. 好", ("3", True))]:
            self.assertEqual(h.typed_answer(words, self.choice), want, words)
        # Past its options, after an ASCII letter, joined to more digits, not at the start: closed, then said
        for words in ("12点开会", "5", "v2", "1.5 版本", "10:30", "选 1", "0"):
            self.assertEqual(h.typed_answer(words, self.choice), (h.ESC, True), words)

    def test_several_questions_or_multiple_choice_are_closed(self):
        self.assertEqual(h.typed_answer("1", dict(self.choice, ask_multi=True)), (h.ESC, True))

    def test_a_permission_box(self):
        p = {"ask_kind": "permission"}
        for words in ("允许", "可以。", "OK", " y ", "同意!", "好"):
            self.assertEqual(h.typed_answer(words, p), ("yes", False), words)
        for words in ("不行", "拒绝", "No.", "n", "不要"):
            self.assertEqual(h.typed_answer(words, p), ("no", False), words)
        self.assertEqual(h.typed_answer("换个目录写", p), ("no", True))

    def test_other_kinds_are_not_answered_by_typing(self):
        self.assertIsNone(h.typed_answer("1", {"ask_kind": "gate", "ask_opts": ["Trust"]}))
        self.assertIsNone(h.typed_answer("1", {}))


if __name__ == "__main__":
    unittest.main(verbosity=2)
