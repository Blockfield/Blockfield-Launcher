import importlib.util
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "check-i18n.py"
GLOSSARY_SRC = ROOT / "docs" / "i18n-glossary.json"


def _load_module():
    spec = importlib.util.spec_from_file_location("check_i18n", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


check_i18n = _load_module()

EN_HEADER = (
    'msgid ""\n'
    'msgstr ""\n'
    '"Content-Type: text/plain; charset=UTF-8\\n"\n'
    '"Language: en\\n"\n'
    '"Plural-Forms: nplurals=2; plural=(n != 1);\\n"\n\n'
)

UK_HEADER = (
    'msgid ""\n'
    'msgstr ""\n'
    '"Content-Type: text/plain; charset=UTF-8\\n"\n'
    '"Language: uk\\n"\n'
    '"Plural-Forms: nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : '
    'n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);\\n"\n\n'
)


def _write(base: Path, rel: str, text: str) -> None:
    target = base / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text, encoding="utf-8")


class CheckI18nTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        (self.root / "docs").mkdir(parents=True, exist_ok=True)
        shutil.copy2(GLOSSARY_SRC, self.root / "docs" / "i18n-glossary.json")

        # Minimal clean baseline repo
        _write(
            self.root,
            "native/app/lang/eng/LC_MESSAGES/blockfield-native.po",
            EN_HEADER
            + 'msgid "ВОЙТИ"\n'
            + 'msgstr "SIGN IN"\n\n'
            + 'msgid ""\n'
            + '"Выделено {} ГБ "\n'
            + '"из 100%"\n'
            + 'msgstr ""\n'
            + '"{} GB allocated "\n'
            + '"of 100%"\n\n'
            + 'msgctxt "btn"\n'
            + 'msgid "Открыть"\n'
            + 'msgstr "Open"\n\n'
            + 'msgid "1 файл"\n'
            + 'msgid_plural "{n} файлов"\n'
            + 'msgstr[0] "1 file"\n'
            + 'msgstr[1] "{n} files"\n\n'
            + 'msgid "Поддержка %s (%d)"\n'
            + 'msgstr "Support %s (%d)"\n',
        )
        _write(
            self.root,
            "native/app/lang/ukr/LC_MESSAGES/blockfield-native.po",
            UK_HEADER
            + 'msgid "ВОЙТИ"\n'
            + 'msgstr "УВІЙТИ"\n\n'
            + 'msgid ""\n'
            + '"Выделено {} ГБ "\n'
            + '"из 100%"\n'
            + 'msgstr ""\n'
            + '"Виділено {} ГБ "\n'
            + '"зі 100%"\n\n'
            + 'msgctxt "btn"\n'
            + 'msgid "Открыть"\n'
            + 'msgstr "Відкрити"\n\n'
            + 'msgid "1 файл"\n'
            + 'msgid_plural "{n} файлов"\n'
            + 'msgstr[0] "{n} файл"\n'
            + 'msgstr[1] "{n} файли"\n'
            + 'msgstr[2] "{n} файлів"\n\n'
            + 'msgid "Поддержка %s (%d)"\n'
            + 'msgstr "Підтримка %s (%d)"\n',
        )
        _write(
            self.root,
            "native/app/ui/app.slint",
            "export component App {\n"
            '    property <string> a: @tr("ВОЙТИ");\n'
            '    property <string> b: @tr("Выделено {} ГБ из 100%", 4);\n'
            '    property <string> c: @tr("btn" => "Открыть");\n'
            '    property <string> d: @tr("1 файл" | "{n} файлов" % 2);\n'
            "}\n",
        )
        _write(
            self.root,
            "native/app/ui/lang.slint",
            "export component LangPicker {\n"
            '    property <string> ru: "Русский";\n'
            '    property <string> uk: "Українська";\n'
            '    property <string> en: "English";\n'
            "}\n",
        )
        _write(
            self.root,
            "native/app/src/main.rs",
            "const TABLE: [(&str, [&str; 3]); 1] = [\n"
            '    ("err", ["Лобби", "Лобі", "Lobby"]),\n'
            "];\n"
            "fn ok(n: usize) -> String {\n"
            "    // Комментарий с кириллицей допустим\n"
            "    /* /* Вложенный комментарий с кириллицей */ */\n"
            '    eprintln!("Отладочный лог: {n}");\n'
            '    log::warn!("Предупреждение: {n}");\n'
            '    let _g = tr("Поддержка %s (%d)");\n'
            '    let _ignored = "Маркер"; // i18n-ignore: wire sentinel\n'
            "    tr!(\n"
            '        format!("Игроков: {n}"),\n'
            '        format!("Гравців: {n}"),\n'
            '        format!("Players: {n}"),\n'
            "    )\n"
            "}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            '    fn helper() -> &\'static str { "Тестовая строка" }\n'
            "}\n",
        )
        _write(
            self.root,
            "native/app/src/fixtures.rs",
            'pub const SAMPLE: &str = "Фикстура на русском";\n',
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_clean_repo_passes(self) -> None:
        self.assertEqual(check_i18n.validate_repo(self.root), [])

    def test_po_duplicate_empty_fuzzy_and_obsolete_detected(self) -> None:
        _write(
            self.root,
            "native/app/lang/eng/LC_MESSAGES/blockfield-native.po",
            EN_HEADER
            + "#, fuzzy\n"
            + 'msgid "ВОЙТИ"\n'
            + 'msgstr "SIGN IN"\n\n'
            + 'msgid "ВОЙТИ"\n'
            + 'msgstr ""\n\n'
            + '#~ msgid "Старое"\n',
        )
        errors = check_i18n.validate_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("fuzzy translation", joined)
        self.assertIn("duplicate msgid", joined)
        self.assertIn("obsolete commented entry", joined)

    def test_po_missing_plural_index_and_empty_msgstr_detected(self) -> None:
        _write(
            self.root,
            "native/app/lang/ukr/LC_MESSAGES/blockfield-native.po",
            UK_HEADER
            + 'msgid "ВОЙТИ"\n'
            + 'msgstr ""\n\n'
            + 'msgid "1 файл"\n'
            + 'msgid_plural "{n} файлов"\n'
            + 'msgstr[0] "{n} файл"\n'
            + 'msgstr[1] ""\n',
        )
        errors = check_i18n.validate_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("empty translation", joined)
        self.assertIn("missing msgstr indices [2]", joined)
        self.assertIn("empty msgstr[1]", joined)

    def test_po_parity_and_placeholder_mismatch_detected(self) -> None:
        _write(
            self.root,
            "native/app/lang/eng/LC_MESSAGES/blockfield-native.po",
            EN_HEADER
            + 'msgid "ВОЙТИ"\n'
            + 'msgstr "SIGN IN"\n\n'
            + 'msgid "Выделено {} ГБ из 100%"\n'
            + 'msgstr "Allocated GB of 100%"\n',
        )
        errors = check_i18n.validate_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("[po-parity]", joined)
        self.assertIn("[placeholders]", joined)

    def test_glossary_rules_enforced_across_po_and_rust(self) -> None:
        _write(
            self.root,
            "native/app/lang/eng/LC_MESSAGES/blockfield-native.po",
            EN_HEADER
            + 'msgid "ВОЙТИ"\n'
            + 'msgstr "BlockField кириллица"\n\n'
            + 'msgid "Выделено {} ГБ из 100%"\n'
            + 'msgstr "{} GB of 100%"\n\n'
            + 'msgctxt "btn"\n'
            + 'msgid "Открыть"\n'
            + 'msgstr "Open"\n\n'
            + 'msgid "1 файл"\n'
            + 'msgid_plural "{n} файлов"\n'
            + 'msgstr[0] "1 file"\n'
            + 'msgstr[1] "{n} files"\n\n'
            + 'msgid "Поддержка %s (%d)"\n'
            + 'msgstr "Support %s (%d)"\n',
        )
        _write(
            self.root,
            "native/app/lang/ukr/LC_MESSAGES/blockfield-native.po",
            UK_HEADER
            + 'msgid "ВОЙТИ"\n'
            + 'msgstr "Увійты спробуйте"\n\n'
            + 'msgid "Выделено {} ГБ из 100%"\n'
            + 'msgstr "{} ГБ зі 100%"\n\n'
            + 'msgctxt "btn"\n'
            + 'msgid "Открыть"\n'
            + 'msgstr "Відкрити"\n\n'
            + 'msgid "1 файл"\n'
            + 'msgid_plural "{n} файлов"\n'
            + 'msgstr[0] "{n} файл"\n'
            + 'msgstr[1] "{n} файли"\n'
            + 'msgstr[2] "{n} файлів"\n\n'
            + 'msgid "Поддержка %s (%d)"\n'
            + 'msgstr "Підтримка %s (%d)"\n',
        )
        _write(
            self.root,
            "core/launcher-core/src/lib.rs",
            "fn bad() -> &'static str {\n"
            '    tr!("Войти в хаб", "Увійти в хаб", "Join BlockField")\n'
            "}\n",
        )
        errors = check_i18n.validate_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("[glossary:brand_casing]", joined)
        self.assertIn("[glossary:cyrillic_in_en]", joined)
        self.assertIn("[glossary:russian_letters_in_uk]", joined)
        self.assertIn("[glossary:formal_vy_uk]", joined)
        self.assertIn("[glossary:hub_public_ru]", joined)
        self.assertIn("[glossary:hub_public_uk]", joined)

    def test_legal_context_exempts_formal_vy_only(self) -> None:
        _write(
            self.root,
            "native/app/ui/app.slint",
            "export component App {\n"
            '    property <string> l: @tr("legal" => "Попробуйте позже");\n'
            "}\n",
        )
        _write(
            self.root,
            "native/app/lang/eng/LC_MESSAGES/blockfield-native.po",
            EN_HEADER
            + 'msgctxt "legal"\nmsgid "Попробуйте позже"\nmsgstr "Try later"\n',
        )
        _write(
            self.root,
            "native/app/lang/ukr/LC_MESSAGES/blockfield-native.po",
            UK_HEADER
            + 'msgctxt "legal"\nmsgid "Попробуйте позже"\nmsgstr "Спробуйте пізніше"\n',
        )
        _write(self.root, "native/app/src/main.rs", "fn main() {}\n")
        self.assertEqual(check_i18n.validate_repo(self.root), [])

    def test_missing_and_unused_po_keys_detected(self) -> None:
        _write(
            self.root,
            "native/app/ui/app.slint",
            "export component App {\n"
            '    property <string> a: @tr("ВОЙТИ");\n'
            '    property <string> b: @tr("НОВАЯ КНОПКА");\n'
            "}\n",
        )
        errors = check_i18n.validate_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("[po-missing]", joined)
        self.assertIn("НОВАЯ КНОПКА", joined)
        self.assertIn("[po-unused]", joined)
        self.assertIn("Выделено {} ГБ из 100%", joined)

    def test_slint_unwrapped_cyrillic_detected(self) -> None:
        _write(
            self.root,
            "native/app/ui/extra.slint",
            "export component Extra {\n"
            '    property <string> bad: "Необёрнутая строка";\n'
            '    property <string> ok: "Игнор"; // i18n-ignore: debug label\n'
            "}\n",
        )
        errors = check_i18n.validate_repo(self.root)
        self.assertEqual(len(errors), 1)
        self.assertIn("[slint-unwrapped]", errors[0])
        self.assertIn("Необёрнутая строка", errors[0])

    def test_rust_unwrapped_cyrillic_and_code_after_cfg_test(self) -> None:
        _write(
            self.root,
            "core/launcher-app/src/sample.rs",
            "#[cfg(test)]\n"
            "mod tests {\n"
            '    fn ignored() { let _ = "В тестах можно"; }\n'
            "}\n"
            "pub fn prod() -> &'static str {\n"
            '    let _raw = r#"Сырая строка"#;\n'
            '    "Обычная строка"\n'
            "}\n",
        )
        errors = check_i18n.validate_repo(self.root)
        self.assertEqual(len(errors), 2)
        joined = "\n".join(errors)
        self.assertIn("Сырая строка", joined)
        self.assertIn("Обычная строка", joined)
        self.assertNotIn("В тестах можно", joined)

    def test_rust_tr_macro_placeholder_mismatch_and_trn_gettext(self) -> None:
        _write(
            self.root,
            "core/launcher-app/src/sample.rs",
            "fn f(n: usize) -> String {\n"
            '    let _ = trn("1 файл", "{n} файлов", n);\n'
            '    tr!(format!("Шаг {n}"), format!("Крок"), format!("Step {n}"))\n'
            "}\n",
        )
        errors = check_i18n.validate_repo(self.root)
        self.assertEqual(len(errors), 1)
        self.assertIn("[placeholders]", errors[0])


if __name__ == "__main__":
    unittest.main()
