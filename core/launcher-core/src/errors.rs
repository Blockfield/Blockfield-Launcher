//! Friendly error mapping, first ported from `src/lib/errors.ts`; the message follows the
//! launcher language (`crate::i18n`) and the raw text stays in the details.

use crate::tr;

/// Where the failed call came from; picks the fallback/network message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorContext {
    ModpackCheck,
    ModpackDownload,
    Launch,
    LauncherUpdate,
    SettingsSave,
    SettingsLoad,
    SkinUpload,
    Account,
    SelectProfile,
}

impl ErrorContext {
    /// Parse the TS `ErrorContext` string union member.
    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "modpack-check" => Some(Self::ModpackCheck),
            "modpack-download" => Some(Self::ModpackDownload),
            "launch" => Some(Self::Launch),
            "launcher-update" => Some(Self::LauncherUpdate),
            "settings-save" => Some(Self::SettingsSave),
            "settings-load" => Some(Self::SettingsLoad),
            "skin-upload" => Some(Self::SkinUpload),
            "account" => Some(Self::Account),
            "select-profile" => Some(Self::SelectProfile),
            _ => None,
        }
    }

    fn fallback(self) -> &'static str {
        match self {
            Self::ModpackCheck => tr!(
                "Не удалось проверить обновление пака.",
                "Не вдалося перевірити оновлення пака.",
                "Couldn't check for a pack update."
            ),
            Self::ModpackDownload => tr!(
                "Не удалось скачать обновление пака.",
                "Не вдалося завантажити оновлення пака.",
                "Couldn't download the pack update."
            ),
            Self::Launch => tr!(
                "Не удалось запустить игру.",
                "Не вдалося запустити гру.",
                "Couldn't start the game."
            ),
            Self::LauncherUpdate => tr!(
                "Не удалось проверить или установить обновление лаунчера.",
                "Не вдалося перевірити або встановити оновлення лаунчера.",
                "Couldn't check or install the launcher update."
            ),
            Self::SettingsSave => tr!(
                "Не удалось сохранить настройки. Подробности — ниже.",
                "Не вдалося зберегти налаштування. Деталі — нижче.",
                "Couldn't save the settings. Details below."
            ),
            Self::SettingsLoad => tr!(
                "Не удалось загрузить настройки. Проверь доступ к папке настроек и повтори.",
                "Не вдалося завантажити налаштування. Перевір доступ до теки налаштувань і повтори.",
                "Couldn't load the settings. Check access to the settings folder and try again."
            ),
            Self::SkinUpload => tr!(
                "Не удалось загрузить скин. Подробности — ниже.",
                "Не вдалося завантажити скін. Деталі — нижче.",
                "Couldn't upload the skin. Details below."
            ),
            Self::Account => tr!(
                "Сервер аккаунтов не ответил на запрос. Повтори через минуту.",
                "Сервер акаунтів не відповів на запит. Повтори за хвилину.",
                "The account server didn't answer. Try again in a minute."
            ),
            Self::SelectProfile => tr!(
                "Не удалось переключить профиль.",
                "Не вдалося перемкнути профіль.",
                "Couldn't switch the profile."
            ),
        }
    }

    fn network(self) -> &'static str {
        match self {
            Self::ModpackCheck | Self::ModpackDownload | Self::Launch => tr!(
                "Нет связи с blockfield.pro. Проверь интернет и повтори.",
                "Немає зв'язку з blockfield.pro. Перевір інтернет і повтори.",
                "Can't reach blockfield.pro. Check your connection and try again."
            ),
            Self::LauncherUpdate => tr!(
                "Нет связи с сервером обновлений лаунчера. Проверь интернет и повтори.",
                "Немає зв'язку із сервером оновлень лаунчера. Перевір інтернет і повтори.",
                "Can't reach the launcher update server. Check your connection and try again."
            ),
            Self::SettingsSave | Self::SettingsLoad => self.fallback(),
            Self::SkinUpload | Self::Account => tr!(
                "Нет связи с сервером аккаунтов skins.blockfield.pro. Проверь интернет и повтори.",
                "Немає зв'язку із сервером акаунтів skins.blockfield.pro. Перевір інтернет і повтори.",
                "Can't reach the account server skins.blockfield.pro. Check your connection and try again."
            ),
            Self::SelectProfile => tr!(
                "Не удалось переключить профиль. Проверь интернет и повтори.",
                "Не вдалося перемкнути профіль. Перевір інтернет і повтори.",
                "Couldn't switch the profile. Check your connection and try again."
            ),
        }
    }
}

/// Re-login marker passed through untouched by `friendlyError`.
pub const SESSION_EXPIRED: &str = "SESSION_EXPIRED";

/// Drasl answers by prefix: (prefix, ru, uk, en). Unknown answers stay in the details only.
const DRASL_ERRORS: [(&str, [&str; 3]); 4] = [
    (
        "Invalid credentials",
        [
            "Неверный никнейм или пароль.",
            "Невірний нікнейм або пароль.",
            "Wrong nickname or password.",
        ],
    ),
    (
        "That username is taken",
        [
            "Этот никнейм уже занят.",
            "Цей нікнейм уже зайнятий.",
            "This nickname is taken.",
        ],
    ),
    (
        "That player name is taken",
        [
            "Этот никнейм уже занят.",
            "Цей нікнейм уже зайнятий.",
            "This nickname is taken.",
        ],
    ),
    (
        "Invalid password",
        [
            "Пароль слишком короткий: нужно не меньше 8 символов.",
            "Пароль закороткий: потрібно щонайменше 8 символів.",
            "The password is too short: use at least 8 characters.",
        ],
    ),
];

// Substrings of reqwest/OS failures surfaced through Rust `format!("...: {e}")`.
const NETWORK_HINTS: [&str; 7] = [
    "error trying to connect",
    "error sending request",
    "dns error",
    "connection refused",
    "timed out",
    "network is unreachable",
    "tcp connect",
];

fn looks_like_network_error(raw: &str) -> bool {
    let lower = raw.to_lowercase();
    NETWORK_HINTS.iter().any(|hint| lower.contains(hint))
}

/// The test pack is served only while the test server is up.
pub const TEST_SERVER_OFF: &str = "TEST_SERVER_OFF";

/// Operations report these in Russian (the key, also kept in the details); the player sees
/// the variant for the launcher language.
const PROFILE_ERRORS: [(&str, [&str; 3]); 12] = [
    (
        TEST_SERVER_OFF,
        [
            "Тестовый сервер выключен. Лаунчер сам заметит, когда его включат.",
            "Тестовий сервер вимкнено. Лаунчер сам помітить, коли його увімкнуть.",
            "The test server is off. The launcher will notice when it's back on.",
        ],
    ),
    (
        "Укажите адрес мастерской в настройках выбранного профиля.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Укажи адрес мастерской в настройках этого профиля.",
            "Вкажи адресу майстерні в налаштуваннях цього профілю.",
            "Set the workshop address in this profile's settings.",
        ],
    ),
    (
        "Мастерской нужен отдельный адрес: смена порта игрового адреса не меняет профиль.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Мастерской нужен отдельный адрес: другой порт игрового адреса не подходит.",
            "Майстерні потрібна окрема адреса: інший порт ігрової адреси не підходить.",
            "The workshop needs its own address; another port of the game address won't do.",
        ],
    ),
    (
        "Для игры, мастерской и теста нужны отдельные папки, без вложения одной в другую.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Для игры, мастерской и теста нужны отдельные папки, одна не внутри другой.",
            "Для гри, майстерні й тесту потрібні окремі теки, одна не всередині іншої.",
            "The game, the workshop and the test need separate folders, none inside another.",
        ],
    ),
    (
        "Нужен адрес сервера: хост и необязательный порт, без ссылки или пробелов.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Нужен адрес сервера: хост и необязательный порт, без ссылки и пробелов.",
            "Потрібна адреса сервера: хост і необов'язковий порт, без посилання й пробілів.",
            "Enter a server address: a host and an optional port, no link or spaces.",
        ],
    ),
    (
        "Закройте игру перед сменой профиля.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Закрой игру перед сменой профиля.",
            "Закрий гру перед зміною профілю.",
            "Close the game before switching the profile.",
        ],
    ),
    (
        "Закройте игру перед изменением настроек.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Закрой игру перед изменением настроек.",
            "Закрий гру перед зміною налаштувань.",
            "Close the game before changing settings.",
        ],
    ),
    (
        "Дождитесь завершения текущей операции.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Дождись завершения текущей операции.",
            "Дочекайся завершення поточної операції.",
            "Wait for the current operation to finish.",
        ],
    ),
    (
        "Профиль изменился. Откройте настройки заново.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Профиль изменился. Открой настройки заново.",
            "Профіль змінився. Відкрий налаштування знову.",
            "The profile changed. Open the settings again.",
        ],
    ),
    (
        "Профиль изменился. Повторите проверку файлов.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Профиль изменился. Повтори проверку файлов.",
            "Профіль змінився. Повтори перевірку файлів.",
            "The profile changed. Verify the files again.",
        ],
    ),
    (
        "Профиль изменился. Повторите проверку.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Профиль изменился. Повтори проверку.",
            "Профіль змінився. Повтори перевірку.",
            "The profile changed. Check again.",
        ],
    ),
    (
        "Аккаунт сменился до загрузки, скин не отправлен. Выберите его ещё раз.", // i18n-ignore: internal PROFILE_ERRORS lookup key
        [
            "Аккаунт сменился до загрузки, скин не отправлен. Выбери его ещё раз.",
            "Акаунт змінився до завантаження, скін не надіслано. Обери його ще раз.",
            "The account changed before the upload; the skin wasn't sent. Pick it again.",
        ],
    ),
];

const SETTINGS_ERRORS: [(&str, [&str; 3]); 7] = [
    (
        "Game directory must be a safe absolute path",
        [
            "Выбери отдельную папку для игры, например D:\\Blockfield, а не корень диска.",
            "Обери окрему теку для гри, наприклад D:\\Blockfield, а не корінь диска.",
            "Pick a separate game folder, for example D:\\Blockfield, not a drive root.",
        ],
    ),
    (
        "Game directory cannot be created:",
        [
            "Не удалось создать папку игры. Выбери другую папку или проверь доступ к пути.",
            "Не вдалося створити теку гри. Обери іншу теку або перевір доступ до шляху.",
            "Couldn't create the game folder. Pick another folder or check access to the path.",
        ],
    ),
    (
        "Game directory is not writable:",
        [
            "Нет записи в папку игры. Выбери другую папку или проверь права на запись.",
            "Немає запису в теку гри. Обери іншу теку або перевір права на запис.",
            "The game folder isn't writable. Pick another folder or check write permissions.",
        ],
    ),
    (
        "Selected Java executable does not exist",
        [
            "Выбранный файл Java не найден. Очисти поле для автовыбора или укажи существующий файл.",
            "Обраний файл Java не знайдено. Очисти поле для автовибору або вкажи наявний файл.",
            "The selected Java file wasn't found. Clear the field to pick Java automatically or choose an existing file.",
        ],
    ),
    (
        "Failed to run selected Java:",
        [
            "Выбранная Java не запускается. Очисти поле для автовыбора или выбери другую Java.",
            "Обрана Java не запускається. Очисти поле для автовибору або обери іншу Java.",
            "The selected Java doesn't start. Clear the field to pick Java automatically or choose another one.",
        ],
    ),
    (
        "Selected Java must be a working Java 17 or 21 runtime",
        [
            "Игре нужна Java 17 или 21. Очисти поле для автовыбора или выбери подходящую Java.",
            "Грі потрібна Java 17 або 21. Очисти поле для автовибору або обери відповідну Java.",
            "The game needs Java 17 or 21. Clear the field to pick Java automatically or choose a matching one.",
        ],
    ),
    (
        "RAM must be between",
        [
            "Такой объём RAM недопустим. Уменьши его с учётом памяти компьютера; минимум — 2 ГБ.",
            "Такий обсяг RAM неприпустимий. Зменш його з урахуванням пам'яті комп'ютера; мінімум — 2 ГБ.",
            "This RAM amount isn't allowed. Lower it to fit your computer's memory; the minimum is 2 GB.",
        ],
    ),
];

fn pick(variants: &[&'static str; 3]) -> &'static str {
    tr!(variants[0], variants[1], variants[2])
}

/// Short user-facing message plus the raw text for a details view.
pub struct FriendlyError {
    pub message: String,
    pub raw: String,
}

/// `friendlyError(raw, context)`; `raw` is the already-stringified error.
pub fn friendly_error(raw: &str, context: ErrorContext) -> FriendlyError {
    let message = if let Some((_, variants)) =
        PROFILE_ERRORS.iter().find(|(key, _)| raw.contains(*key))
    {
        pick(variants).to_owned()
    } else if raw.contains(SESSION_EXPIRED) {
        tr!(
            "Сессия истекла. Войди снова.",
            "Сесія завершилася. Увійди знову.",
            "Session expired. Sign in again."
        )
        .to_owned()
    } else if raw.contains("PACK_STALE") {
        tr!(
            "Пак устарел. Открой «Обновления», чтобы скачать свежую сборку.",
            "Пак застарів. Відкрий «Оновлення», щоб завантажити свіжу збірку.",
            "The pack is out of date. Open Updates to download the new build."
        )
        .to_owned()
    } else if raw.contains("PACK_REPAIR") {
        tr!(
            "Файлы игры повреждены. Открой «Обновления», чтобы восстановить их.",
            "Файли гри пошкоджено. Відкрий «Оновлення», щоб відновити їх.",
            "Game files are damaged. Open Updates to repair them."
        )
        .to_owned()
    } else if raw.contains("Java runtime is not installed") {
        tr!(
                "Java не найдена. Открой «Обновления», чтобы установить её, или укажи свою в настройках.",
                "Java не знайдено. Відкрий «Оновлення», щоб установити її, або вкажи свою в налаштуваннях.",
                "Java wasn't found. Open Updates to install it, or pick your own in Settings."
            )
            .to_owned()
    } else if raw.contains("Drasl account server unavailable") {
        tr!(
            "Сервер аккаунтов недоступен. Повтори через минуту.",
            "Сервер акаунтів недоступний. Повтори за хвилину.",
            "The account server is unavailable. Try again in a minute."
        )
        .to_owned()
    } else if context == ErrorContext::Account && raw.contains("Drasl: ") {
        // `String.match(/Drasl: (.*)/)`: first hit, up to end of line.
        let rest = &raw[raw.find("Drasl: ").unwrap() + "Drasl: ".len()..];
        let drasl = rest.split(['\n', '\r']).next().unwrap_or(rest);
        match DRASL_ERRORS
            .iter()
            .find(|(prefix, _)| drasl.starts_with(prefix))
        {
            Some((_, variants)) => pick(variants).to_owned(),
            // Unknown server wording stays in the details, never as the message.
            None => tr!(
                "Сервер аккаунтов отклонил запрос. Подробности — ниже.",
                "Сервер акаунтів відхилив запит. Деталі — нижче.",
                "The account server rejected the request. Details below."
            )
            .to_owned(),
        }
    } else if context == ErrorContext::SettingsSave {
        match SETTINGS_ERRORS
            .iter()
            .find(|(prefix, _)| raw.starts_with(prefix))
        {
            Some((_, variants)) => pick(variants).to_owned(),
            None if looks_like_network_error(raw) => context.network().to_owned(),
            None => context.fallback().to_owned(),
        }
    } else if looks_like_network_error(raw) {
        context.network().to_owned()
    } else {
        context.fallback().to_owned()
    };
    FriendlyError {
        message,
        raw: raw.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_pack_points_at_updates_with_repair_wording() {
        let _guard = crate::i18n::test_serial();
        crate::i18n::set_current(crate::i18n::Lang::Ru);
        let repaired = friendly_error(
            "PACK_REPAIR: pack files changed or are missing. Open Updates to repair them, then launch again.",
            ErrorContext::Launch,
        );
        assert_eq!(
            repaired.message,
            "Файлы игры повреждены. Открой «Обновления», чтобы восстановить их."
        );
    }

    #[test]
    fn missing_java_tells_the_player_what_to_do() {
        let _guard = crate::i18n::test_serial();
        crate::i18n::set_current(crate::i18n::Lang::Ru);
        let missing = friendly_error(
            "Java runtime is not installed. Open Updates to install it or select a Java executable in Settings.",
            ErrorContext::Launch,
        );
        assert_eq!(
            missing.message,
            "Java не найдена. Открой «Обновления», чтобы установить её, или укажи свою в настройках."
        );
    }

    #[test]
    fn account_switch_preserves_skin_message() {
        let _guard = crate::i18n::test_serial();
        crate::i18n::set_current(crate::i18n::Lang::Ru);
        let switched = friendly_error(
            "Аккаунт сменился до загрузки, скин не отправлен. Выберите его ещё раз.",
            ErrorContext::SkinUpload,
        );
        assert_eq!(
            switched.message,
            "Аккаунт сменился до загрузки, скин не отправлен. Выбери его ещё раз."
        );
    }

    #[test]
    fn messages_follow_the_language_and_hide_unknown_drasl_text() {
        let _guard = crate::i18n::test_serial();
        crate::i18n::set_current(crate::i18n::Lang::En);
        let switched = friendly_error(
            "Аккаунт сменился до загрузки, скин не отправлен. Выберите его ещё раз.",
            ErrorContext::SkinUpload,
        );
        let profile_changed_en = friendly_error(
            "Профиль изменился. Повторите проверку.",
            ErrorContext::ModpackCheck,
        );
        crate::i18n::set_current(crate::i18n::Lang::Uk);
        let profile_changed_uk = friendly_error(
            "Профиль изменился. Повторите проверку.",
            ErrorContext::ModpackCheck,
        );
        let unknown = friendly_error("Drasl: Something odd happened", ErrorContext::Account);
        crate::i18n::set_current(crate::i18n::Lang::Ru);
        let profile_changed_ru = friendly_error(
            "Профиль изменился. Повторите проверку.",
            ErrorContext::ModpackCheck,
        );
        assert_eq!(
            switched.message,
            "The account changed before the upload; the skin wasn't sent. Pick it again."
        );
        assert_eq!(
            profile_changed_en.message,
            "The profile changed. Check again."
        );
        assert_eq!(
            profile_changed_uk.message,
            "Профіль змінився. Повтори перевірку."
        );
        assert_eq!(
            profile_changed_ru.message,
            "Профиль изменился. Повтори проверку."
        );
        assert!(!unknown.message.contains("Something odd"));
        assert!(
            unknown.raw.contains("Something odd"),
            "details keep the server text"
        );
    }

    #[test]
    fn pack_stale_session_expired_and_network_routing() {
        let _guard = crate::i18n::test_serial();
        crate::i18n::set_current(crate::i18n::Lang::En);
        let stale = friendly_error("PACK_STALE: outdated", ErrorContext::Launch);
        let expired = friendly_error("x SESSION_EXPIRED y", ErrorContext::Launch);
        let net = friendly_error(
            "tcp connect error: connection refused",
            ErrorContext::Account,
        );
        let fallback = friendly_error("Drasl: Invalid credentials", ErrorContext::Launch);
        crate::i18n::set_current(crate::i18n::Lang::Ru);
        assert!(stale.message.contains("out of date"));
        assert!(expired.message.contains("Session expired"));
        assert!(net.message.contains("skins.blockfield.pro"));
        assert_eq!(fallback.message, "Couldn't start the game.");
    }
}
