"""Unit coverage for the replay-time old->new role translation."""

from __future__ import annotations

import unittest

from role_translate import translate_config_toml, translate_expect_text, translate_role_argv


class TranslateConfigTomlTests(unittest.TestCase):
    """`translate_config_toml`'s narrow scope: only `[roles.*]` table
    headers and `*.chains` entry keys are rewritten; account names and
    other free text, including a look-alike outside a chains table, are
    left alone."""

    def test_role_table_and_its_subtable_are_renamed(self):
        text = (
            "[roles.explorer]\nwrite_scope = \"none\"\n\n"
            "[roles.explorer.models]\ncodex = \"gpt-test\"\n"
        )
        self.assertEqual(
            translate_config_toml(text),
            "[roles.scout]\nwrite_scope = \"none\"\n\n"
            "[roles.scout.models]\ncodex = \"gpt-test\"\n",
        )

    def test_chain_entry_key_is_renamed_but_its_seat_values_are_not(self):
        text = "[projects.sandbox.chains]\nexplorer = [\"explorer-seat\"]\n"
        self.assertEqual(
            translate_config_toml(text),
            "[projects.sandbox.chains]\nscout = [\"explorer-seat\"]\n",
        )

    def test_account_names_and_free_text_values_survive_untouched(self):
        text = (
            "[accounts.explorer-seat]\nkind = \"codex\"\npool = \"codex:explorer\"\n"
        )
        self.assertEqual(translate_config_toml(text), text)

    def test_a_table_outside_chains_is_never_treated_as_a_chains_table(self):
        text = "[projects.sandbox]\nexplorer = \"not a chain entry\"\n"
        self.assertEqual(translate_config_toml(text), text)

    def test_council_is_left_unchanged(self):
        text = "[roles.council]\nwrite_scope = \"none\"\n"
        self.assertEqual(translate_config_toml(text), text)


class TranslateRoleArgvTests(unittest.TestCase):
    """`translate_role_argv` rewrites `--role <old>` on every CLI surface
    it appears on, leaves argv with no `--role` or an already-current
    value unchanged."""

    def test_dispatch_role_value_is_translated(self):
        argv = ["dispatch", "--dry-run", "--role", "fixer", "/proj", "fix it"]
        self.assertEqual(
            translate_role_argv(argv),
            ["dispatch", "--dry-run", "--role", "builder", "/proj", "fix it"],
        )

    def test_backlog_ask_role_value_is_translated(self):
        argv = ["backlog", "ask", "q", "--role", "fixer"]
        self.assertEqual(
            translate_role_argv(argv),
            ["backlog", "ask", "q", "--role", "builder"],
        )

    def test_backlog_add_role_value_is_translated(self):
        argv = ["backlog", "add", "title", "--role", "oracle"]
        self.assertEqual(
            translate_role_argv(argv),
            ["backlog", "add", "title", "--role", "seer"],
        )

    def test_argv_without_role_is_unchanged(self):
        argv = ["workers"]
        self.assertEqual(translate_role_argv(argv), argv)

    def test_council_role_already_current_is_left_alone(self):
        argv = ["council", "--role", "council"]
        self.assertEqual(translate_role_argv(argv), argv)


class TranslateExpectTextTests(unittest.TestCase):
    """`translate_expect_text`'s fixed anchor positions (card role line,
    `role=` field, chain-exhausted refusal, fallback-policy sentence,
    review-policy common nouns) translate, while a history reader's
    verbatim old-name output is left untouched."""

    def test_card_role_line_is_translated(self):
        text = "  role        Explorer\n  column      Execute  (stage, not a role — spec §12)\n"
        self.assertEqual(
            translate_expect_text(text),
            "  role        Scout\n  column      Execute  (stage, not a role — spec §12)\n",
        )

    def test_would_log_role_field_is_translated_but_the_account_name_is_not(self):
        text = (
            "event=dispatch\ttask=<ID>\tproject=sandbox\trole=explorer\t"
            "account=explorer-seat\tpool=codex:test\toutcome=chain-primary"
        )
        self.assertEqual(
            translate_expect_text(text),
            "event=dispatch\ttask=<ID>\tproject=sandbox\trole=scout\t"
            "account=explorer-seat\tpool=codex:test\toutcome=chain-primary",
        )

    def test_chain_exhausted_refusal_is_translated(self):
        text = "\nevery account in the Explorer chain for 'sandbox' is unavailable:\n  - seat-a: x"
        self.assertEqual(
            translate_expect_text(text),
            "\nevery account in the Scout chain for 'sandbox' is unavailable:\n  - seat-a: x",
        )

    def test_degrade_once_fallback_policy_sentence_is_translated(self):
        text = (
            "\nevery account in the Fixer chain for 'sandbox' is unavailable:\n"
            "  - seat-a: outage a\n\n"
            "Fixer's fallback policy is degrade_once, which accepts only one step down."
        )
        self.assertEqual(
            translate_expect_text(text),
            "\nevery account in the Builder chain for 'sandbox' is unavailable:\n"
            "  - seat-a: outage a\n\n"
            "Builder's fallback policy is degrade_once, which accepts only one step down.",
        )

    def test_a_history_reads_old_role_word_is_left_alone(self):
        # `tasks`/`result` render an on-disk record verbatim forever — this
        # must never be rewritten, even though it is the same old word.
        text = "# Result — task <ID>\nRole: Designer\nStatus: done\n\nthe designer's finding"
        self.assertEqual(translate_expect_text(text), text)

    def test_a_history_role_column_is_left_alone(self):
        text = "<ID>      fixer      old-seat   recorded    done #3"
        self.assertEqual(translate_expect_text(text), text)

    def test_review_policy_common_noun_phrases_are_translated(self):
        text = (
            "After 2 REVISE round(s), stop asking for another review and "
            "escalate to the orchestrator instead.\n"
            "Timeout: 30 minute(s) — `multiverse sweep` flags a reviewer "
            "still running past this.\n"
            "Run tests: no — the orchestrator already ran the mutations\n"
            "reviewer seats:\n"
            "  (no project configures a reviewer chain)\n"
            "reviewer dispatch budget:\n"
        )
        self.assertEqual(
            translate_expect_text(text),
            "After 2 REVISE round(s), stop asking for another review and "
            "escalate to the nexus instead.\n"
            "Timeout: 30 minute(s) — `multiverse sweep` flags a critic "
            "still running past this.\n"
            "Run tests: no — the nexus already ran the mutations\n"
            "critic seats:\n"
            "  (no project configures a critic chain)\n"
            "critic dispatch budget:\n",
        )


class TranslateProseRolesTests(unittest.TestCase):
    """`translate_prose_roles`'s blanket old->new rewrite over live
    prose: case preservation, box-footer width/centering, hyphenated
    identifiers left alone, and the narrow brief-template anchors that
    capitalise "Nexus" without touching a genuine nearby role word."""

    def test_boxed_role_labels_keep_width_and_centering(self):
        from role_translate import ROLE_RENAME, translate_prose_roles

        def footer(role, width, short=""):
            """A box-footer line with `role` centered in its dash rails."""
            label = f" {role} "
            tail = f" {short} " if short else ""
            rails = width - 2 - len(label) - len(tail)
            return "└" + "─" * (rails // 2) + label + "─" * (rails - rails // 2) + tail + "┘"

        for old, new in ROLE_RENAME.items():
            for width in (37, 38):
                for case in (str.lower, str.title, str.upper):
                    for short in ("", "sbx"):
                        with self.subTest(role=old, width=width, case=case, short=short):
                            original = footer(case(old), width, short)
                            self.assertEqual(translate_prose_roles(original),
                                             footer(case(new), width, short))

        original = "│ " + footer("fixer", 37) + " " + footer("explorer", 37) + " │\n"
        expected = "│ " + footer("builder", 37) + " " + footer("scout", 37) + " │\n"
        self.assertEqual(translate_prose_roles(original), expected)
        self.assertEqual(translate_prose_roles(expected), expected)
        unchanged = footer("asked", 37) + "\n" + footer("explorer-seat", 38)
        self.assertEqual(translate_prose_roles(unchanged), unchanged)
        self.assertEqual(translate_prose_roles("fixer ─────\n"), "builder ─────\n")

    def test_case_insensitive_word_forms_are_preserved(self):
        from role_translate import translate_prose_roles

        self.assertEqual(
            translate_prose_roles(
                "Reviewer effort; a reviewer still running; "
                "escalate to the orchestrator; REVIEWER seats"
            ),
            "Critic effort; a critic still running; "
            "escalate to the nexus; CRITIC seats",
        )

    def test_review_policy_python_prose_matches_rust_after_translation(self):
        from role_translate import translate_prose_roles

        python = (
            "Low-risk batching: on — up to 6 merged low-risk lane(s) "
            "accumulate for one Reviewer over several lanes.\n"
            "After 2 REVISE round(s), stop asking for another review and "
            "escalate to the orchestrator instead.\n"
            "Reviewer effort: medium.\n"
            "Timeout: 30 minute(s) — `multiverse sweep` flags a reviewer "
            "still running past this.\n"
            "Run tests: no — the orchestrator already ran the mutations "
            "and the full suite; read and reason only, do not rerun the suite.\n"
            "Reviewer dispatch budget: 3 per project per rolling 24h window\n"
            "\n"
            "reviewer seats:\n"
            "  (no project configures a reviewer chain)\n"
            "\n"
            "reviewer dispatch budget:\n"
            "  sandbox: 0/3 in the last 24h\n"
        )
        self.assertEqual(
            translate_prose_roles(python),
            "Low-risk batching: on — up to 6 merged low-risk lane(s) "
            "accumulate for one Critic over several lanes.\n"
            "After 2 REVISE round(s), stop asking for another review and "
            "escalate to the nexus instead.\n"
            "Critic effort: medium.\n"
            "Timeout: 30 minute(s) — `multiverse sweep` flags a critic "
            "still running past this.\n"
            "Run tests: no — the nexus already ran the mutations "
            "and the full suite; read and reason only, do not rerun the suite.\n"
            "Critic dispatch budget: 3 per project per rolling 24h window\n"
            "\n"
            "critic seats:\n"
            "  (no project configures a critic chain)\n"
            "\n"
            "critic dispatch budget:\n"
            "  sandbox: 0/3 in the last 24h\n",
        )

    def test_account_hyphen_names_are_not_rewritten(self):
        from role_translate import translate_prose_roles

        text = "account=explorer-seat pool=codex:test"
        self.assertEqual(translate_prose_roles(text), text)

    def test_brief_template_orchestrator_sentences_translate_to_capitalised_nexus(self):
        # Card 20261219-b-d92ef9: the oracle still renders "the
        # orchestrator" in these three brief/result-template sentences;
        # Rust's `brief.rs` now renders "the Nexus". The translator must
        # produce Rust's exact bytes, capital included, so diff_fuzz sees
        # no divergence here — and must leave Rust's own text unchanged.
        from role_translate import translate_prose_roles

        python = (
            "in your brief: attribute your own session, never the "
            "orchestrator's.\n"
            "references. Not file contents — the orchestrator can read a "
            "file it has a\n"
            "path to, and pasted contents cost it the context this role "
            "exists to save.>\n"
            "silence, because the orchestrator will otherwise assume "
            "coverage.>\n"
        )
        rust = (
            "in your brief: attribute your own session, never the "
            "Nexus's.\n"
            "references. Not file contents — the Nexus can read a "
            "file it has a\n"
            "path to, and pasted contents cost it the context this role "
            "exists to save.>\n"
            "silence, because the Nexus will otherwise assume "
            "coverage.>\n"
        )
        self.assertEqual(translate_prose_roles(python), rust)
        self.assertEqual(translate_prose_roles(rust), rust)

    def test_brief_template_sentences_translate_in_the_full_result_template(self):
        # The whole oracle-shaped result template, as `brief.rs`'s
        # `render_result_template` lays it out: no "orchestrator" survives,
        # and every reader mention becomes the capitalised "Nexus".
        from role_translate import translate_prose_roles

        python = (
            "## Findings\n"
            "<The substance. For Builder, a map: paths, symbols, call sites, line\n"
            "references. Not file contents — the orchestrator can read a file it has a\n"
            "path to, and pasted contents cost it the context this role exists to save.>\n"
            "\n"
            "## What I did not cover\n"
            "<Scope you did not reach, and why. An honest gap is more useful than\n"
            "silence, because the orchestrator will otherwise assume coverage.>\n"
        )
        translated = translate_prose_roles(python)
        self.assertNotIn("orchestrator", translated)
        self.assertNotIn("nexus", translated)
        self.assertEqual(translated.count("the Nexus "), 2)

    def test_dynamic_orchestrator_role_word_near_template_text_stays_lowercase(self):
        # The capitalisation is anchored to the exact template sentences,
        # not to "orchestrator" generally — a real role-rename use right
        # next to one of them keeps the blanket rewrite's lowercase.
        from role_translate import translate_prose_roles

        text = "escalate to the orchestrator; never the orchestrator's."
        self.assertEqual(
            translate_prose_roles(text),
            "escalate to the nexus; never the Nexus's.",
        )

    def test_a_genuine_orchestrators_possessive_not_preceded_by_never_the_still_converts(
        self,
    ):
        # Card `20261103-fixer-2faef1` finding 5: the bare `'s\.` suffix
        # used to exempt *any* sentence ending "orchestrator's.", not only
        # this template's own "never the orchestrator's." — a role-name
        # mention with the same ending, but a different lead-in, must
        # still convert.
        from role_translate import translate_prose_roles

        text = "the final call on this card belongs to the orchestrator's."
        self.assertEqual(
            translate_prose_roles(text),
            "the final call on this card belongs to the nexus's.",
        )


if __name__ == "__main__":
    unittest.main()
