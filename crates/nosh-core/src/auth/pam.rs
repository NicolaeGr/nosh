//! A small binding to the PAM client library.
//!
//! The library is opened at runtime, so a system without PAM still builds and
//! starts the shell. PAM blocks during the conversation, so the service calls
//! this from a blocking thread.
//!
//! The conversation answers one hidden prompt with the typed password and a
//! login prompt with the user name, and records informational and error
//! messages. It cannot ask the user anything else, so the PAM service should
//! put the password module first: a stack that waits on pam_fprintd or a
//! token before pam_unix delays every password check by that module's own
//! timeout, and the service gives up on a check that takes too long.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use zeroize::{Zeroize, Zeroizing};

use crate::auth::model::AuthFailure;

const PAM_SUCCESS: c_int = 0;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;
const PAM_AUTH_ERR: c_int = 7;
const PAM_USER_UNKNOWN: c_int = 10;
const PAM_MAXTRIES: c_int = 11;
const PAM_CONV_ERR: c_int = 19;
const PAM_DISALLOW_NULL_AUTHTOK: c_int = 0x0001;

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

#[repr(C)]
struct PamConv {
    conv: Option<Conversation>,
    appdata_ptr: *mut c_void,
}

type Conversation =
    unsafe extern "C" fn(c_int, *mut *mut PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int;

type Start =
    unsafe extern "C" fn(*const c_char, *const c_char, *const PamConv, *mut *mut c_void) -> c_int;
type Authenticate = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type AccountManagement = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type End = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type StrError = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;

struct PamApi {
    _handle: *mut c_void,
    start: Start,
    authenticate: Authenticate,
    account_management: AccountManagement,
    end: End,
    strerror: StrError,
}

// The function pointers are immutable and PAM keeps state per handle, so one
// loaded library is shared by every caller.
unsafe impl Send for PamApi {}
unsafe impl Sync for PamApi {}

/// The conversation state. PAM receives a pointer to this for the duration of
/// one authentication.
struct ConversationData {
    username: CString,
    /// NUL terminated, so PAM can be handed a C string, and zeroed on drop.
    password: Zeroizing<Vec<u8>>,
    /// A stack can ask more than once. The first prompt of each kind gets the
    /// credential, so a second module cannot read the password by asking for it
    /// again as an OTP or as a second password.
    password_answered: Cell<bool>,
    username_answered: Cell<bool>,
    /// The PAM_TEXT_INFO and PAM_ERROR_MSG texts, in order.
    messages: RefCell<Vec<String>>,
}

/// Copies a password into a NUL terminated buffer that is wiped on drop. The
/// buffer is allocated at its final size, so no push reallocates and leaves an
/// unwiped copy behind in freed memory.
fn nul_terminated(password: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut buffer = Zeroizing::new(Vec::with_capacity(password.len() + 1));
    buffer.extend_from_slice(password);
    buffer.push(0);
    buffer
}

/// Loads the library once. A `None` value means PAM is not installed.
fn api() -> Option<&'static PamApi> {
    static API: OnceLock<Option<PamApi>> = OnceLock::new();
    API.get_or_init(load).as_ref()
}

/// Whether PAM can be loaded.
pub fn available() -> bool {
    api().is_some()
}

fn load() -> Option<PamApi> {
    for candidate in candidates() {
        let Ok(name) = CString::new(candidate.to_string_lossy().as_bytes()) else {
            continue;
        };
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            continue;
        }

        let Some(api) = resolve(handle) else {
            unsafe { libc::dlclose(handle) };
            continue;
        };
        tracing::debug!(path = %candidate.display(), "loaded libpam");
        return Some(api);
    }

    tracing::warn!("libpam was not found, so password prompts are unavailable");
    None
}

fn resolve(handle: *mut c_void) -> Option<PamApi> {
    unsafe {
        Some(PamApi {
            _handle: handle,
            start: symbol(handle, "pam_start")?,
            authenticate: symbol(handle, "pam_authenticate")?,
            account_management: symbol(handle, "pam_acct_mgmt")?,
            end: symbol(handle, "pam_end")?,
            strerror: symbol(handle, "pam_strerror")?,
        })
    }
}

unsafe fn symbol<T: Copy>(handle: *mut c_void, name: &str) -> Option<T> {
    let name = CString::new(name).ok()?;
    let pointer = libc::dlsym(handle, name.as_ptr());
    if pointer.is_null() {
        return None;
    }
    Some(std::mem::transmute_copy::<*mut c_void, T>(&pointer))
}

/// The libraries to try, in order. The plain soname covers every distribution
/// and LD_LIBRARY_PATH, because dlopen searches that itself. The Nix store is
/// only read when nothing before it loads.
fn candidates() -> impl Iterator<Item = PathBuf> {
    [
        PathBuf::from("libpam.so.0"),
        // NixOS keeps libraries outside the loader search path, and the
        // package does not link PAM. The system profile has it when the
        // NixOS PAM module is on, which nosh-auth needs anyway.
        PathBuf::from("/run/current-system/sw/lib/libpam.so.0"),
    ]
    .into_iter()
    .chain(std::iter::once_with(store_candidates).flatten())
}

/// The libpam builds in the Nix store, newest release first, so the choice
/// does not depend on the store hashes.
fn store_candidates() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir("/nix/store") else {
        return Vec::new();
    };
    let names = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok());
    store_releases(names)
        .into_iter()
        .map(|name| Path::new("/nix/store").join(name).join("lib/libpam.so.0"))
        .filter(|library| library.is_file())
        .collect()
}

/// The `<hash>-linux-pam-<version>` store paths, newest version first. Other
/// outputs such as `-doc` or `-man` are skipped.
fn store_releases(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut releases: Vec<(Vec<u64>, String)> = names
        .filter_map(|name| {
            let (_, version) = name.split_once("-linux-pam-")?;
            let parts = version
                .split('.')
                .map(|part| part.parse::<u64>().ok())
                .collect::<Option<Vec<_>>>()?;
            Some((parts, name))
        })
        .collect();
    releases.sort_by(|left, right| right.cmp(left));
    releases.into_iter().map(|(_, name)| name).collect()
}

/// Where Linux-PAM looks for service files: the admin's directory first, then
/// the vendor directories of distributions that ship their stacks in /usr.
const SERVICE_DIRECTORIES: [&str; 3] = ["/etc/pam.d", "/usr/lib/pam.d", "/usr/etc/pam.d"];

/// Whether a PAM service file exists. PAM itself reports a missing service as
/// a start error, but the UI needs to know ahead of time.
pub fn service_exists(service: &str) -> bool {
    service_exists_in(service, SERVICE_DIRECTORIES.iter().map(Path::new))
}

fn service_exists_in<'a>(service: &str, directories: impl IntoIterator<Item = &'a Path>) -> bool {
    // A name with a separator would point outside the service directories.
    if service.is_empty() || service.contains('/') {
        return false;
    }
    directories
        .into_iter()
        .any(|directory| directory.join(service).is_file())
}

/// Checks a password against a PAM service. The informational and error
/// texts PAM sent during the check are appended to `messages`.
pub fn authenticate(
    service: &str,
    username: &str,
    password: &[u8],
    messages: &mut Vec<String>,
) -> Result<(), AuthFailure> {
    let error = |message: &str| AuthFailure::Error(message.to_string());
    let Some(api) = api() else {
        return Err(error("PAM is not available on this system"));
    };

    let service = CString::new(service).map_err(|_| error("invalid PAM service name"))?;
    let user = CString::new(username).map_err(|_| error("invalid user name"))?;

    // Build the C string by hand, so the buffer can be zeroed after use. PAM
    // keeps its own copy and the shell never sees that one again.
    if password.contains(&0) {
        return Err(error("the password contains an invalid character"));
    }
    let password = nul_terminated(password);

    let data = Box::into_raw(Box::new(ConversationData {
        username: user.clone(),
        password,
        password_answered: Cell::new(false),
        username_answered: Cell::new(false),
        messages: RefCell::new(Vec::new()),
    }));
    let conv = PamConv {
        conv: Some(conversation),
        appdata_ptr: data.cast(),
    };

    let mut handle: *mut c_void = std::ptr::null_mut();
    let started = unsafe { (api.start)(service.as_ptr(), user.as_ptr(), &conv, &mut handle) };
    if started != PAM_SUCCESS {
        unsafe { drop(Box::from_raw(data)) };
        return Err(failure(api, handle, started));
    }

    // pam_end hands the status of the last call to the modules' cleanup, so
    // it is the account check's status once that has run.
    let mut last_status = unsafe { (api.authenticate)(handle, PAM_DISALLOW_NULL_AUTHTOK) };
    if last_status == PAM_SUCCESS {
        last_status = unsafe { (api.account_management)(handle, 0) };
    }
    let result = if last_status == PAM_SUCCESS {
        Ok(())
    } else {
        Err(failure(api, handle, last_status))
    };

    unsafe {
        (api.end)(handle, last_status);
        let data = Box::from_raw(data);
        messages.append(&mut data.messages.borrow_mut());
    }
    result
}

/// A failed PAM call. Wrong credentials are told apart from everything else,
/// so only guesses count toward the lockout.
fn failure(api: &PamApi, handle: *mut c_void, code: c_int) -> AuthFailure {
    let text = message(api, handle, code);
    if is_rejection(code) {
        AuthFailure::Rejected(text)
    } else {
        AuthFailure::Error(text)
    }
}

/// Whether a PAM status means the credentials were wrong.
fn is_rejection(code: c_int) -> bool {
    matches!(code, PAM_AUTH_ERR | PAM_USER_UNKNOWN | PAM_MAXTRIES)
}

fn message(api: &PamApi, handle: *mut c_void, code: c_int) -> String {
    let pointer = unsafe { (api.strerror)(handle, code) };
    if pointer.is_null() {
        return format!("authentication failed (code {code})");
    }
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    if text.is_empty() {
        format!("authentication failed (code {code})")
    } else {
        text
    }
}

unsafe extern "C" fn conversation(
    count: c_int,
    messages: *mut *mut PamMessage,
    responses: *mut *mut PamResponse,
    data: *mut c_void,
) -> c_int {
    if count <= 0 || messages.is_null() || responses.is_null() || data.is_null() {
        return PAM_CONV_ERR;
    }

    let data = &*(data as *const ConversationData);
    let count = count as usize;
    let mut answers: Vec<PamResponse> = Vec::with_capacity(count);

    for index in 0..count {
        let message = *messages.add(index);
        if message.is_null() {
            free_answers(&mut answers);
            return PAM_CONV_ERR;
        }

        let source = match (*message).msg_style {
            PAM_PROMPT_ECHO_OFF => {
                if data.password_answered.replace(true) {
                    tracing::warn!("a PAM stack asked for a second password, refusing the check");
                    free_answers(&mut answers);
                    return PAM_CONV_ERR;
                }
                data.password.as_ptr().cast()
            }
            PAM_PROMPT_ECHO_ON => {
                // The user is passed to pam_start, so only a module that asks
                // again for the login name gets it. Any other visible prompt
                // (an OTP, a security question) has no answer here.
                if !asks_for_login((*message).msg) {
                    tracing::warn!("a PAM stack asked a question the shell cannot answer");
                    free_answers(&mut answers);
                    return PAM_CONV_ERR;
                }
                if data.username_answered.replace(true) {
                    tracing::warn!("a PAM stack asked for a second user name, refusing the check");
                    free_answers(&mut answers);
                    return PAM_CONV_ERR;
                }
                data.username.as_ptr()
            }
            style @ (PAM_ERROR_MSG | PAM_TEXT_INFO) => {
                record(data, style, (*message).msg);
                std::ptr::null()
            }
            _ => {
                free_answers(&mut answers);
                return PAM_CONV_ERR;
            }
        };

        // PAM takes ownership of the response and frees it with `free`.
        let response = if source.is_null() {
            std::ptr::null_mut()
        } else {
            libc::strdup(source)
        };
        if !source.is_null() && response.is_null() {
            free_answers(&mut answers);
            return PAM_CONV_ERR;
        }

        answers.push(PamResponse {
            resp: response,
            resp_retcode: 0,
        });
    }

    // PAM frees the array with `free`, so it must come from the C allocator,
    // not from Rust's, which need not be malloc.
    let array = libc::calloc(count, std::mem::size_of::<PamResponse>()).cast::<PamResponse>();
    if array.is_null() {
        free_answers(&mut answers);
        return PAM_CONV_ERR;
    }
    std::ptr::copy_nonoverlapping(answers.as_ptr(), array, count);
    *responses = array;
    PAM_SUCCESS
}

/// Logs a PAM_TEXT_INFO or PAM_ERROR_MSG text, such as fprintd's "Place your
/// finger on the reader", and keeps it for the result.
unsafe fn record(data: &ConversationData, style: c_int, text: *const c_char) {
    if text.is_null() {
        return;
    }
    let text = CStr::from_ptr(text).to_string_lossy().trim().to_string();
    if text.is_empty() {
        return;
    }
    if style == PAM_ERROR_MSG {
        tracing::warn!(message = %text, "PAM reported an error");
    } else {
        tracing::info!(message = %text, "PAM sent a message");
    }
    data.messages.borrow_mut().push(text);
}

/// Whether a visible prompt asks for the login name, like the `login:` prompt
/// of pam_get_user. A missing prompt text is not a login prompt.
unsafe fn asks_for_login(prompt: *const c_char) -> bool {
    if prompt.is_null() {
        return false;
    }
    let prompt = CStr::from_ptr(prompt).to_string_lossy().to_lowercase();
    prompt.contains("login") || prompt.contains("user")
}

/// Frees responses that were never handed to PAM. A response can hold a copy
/// of the password, so it is wiped before it goes back to the allocator.
unsafe fn free_answers(answers: &mut [PamResponse]) {
    for answer in answers.iter_mut() {
        if !answer.resp.is_null() {
            let length = libc::strlen(answer.resp);
            std::slice::from_raw_parts_mut(answer.resp.cast::<u8>(), length).zeroize();
            libc::free(answer.resp.cast());
            answer.resp = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_service_is_reported() {
        assert!(!service_exists("nosh-service-that-does-not-exist"));
    }

    #[test]
    fn only_credential_errors_are_rejections() {
        assert!(is_rejection(PAM_AUTH_ERR));
        assert!(is_rejection(PAM_USER_UNKNOWN));
        assert!(is_rejection(PAM_MAXTRIES));
        // PAM_ACCT_EXPIRED, PAM_SYSTEM_ERR and a conversation error are not.
        assert!(!is_rejection(13));
        assert!(!is_rejection(4));
        assert!(!is_rejection(PAM_CONV_ERR));
    }

    #[test]
    fn store_releases_are_newest_first_and_skip_other_outputs() {
        let names = [
            "bbbb-linux-pam-1.5.3",
            "aaaa-linux-pam-1.6.1",
            "cccc-linux-pam-1.6.1-doc",
            "dddd-linux-pam-1.10.0",
            "eeee-hello-2.12",
        ]
        .map(String::from);

        assert_eq!(
            store_releases(names.into_iter()),
            [
                "dddd-linux-pam-1.10.0",
                "aaaa-linux-pam-1.6.1",
                "bbbb-linux-pam-1.5.3"
            ]
        );
    }

    #[test]
    fn a_service_is_found_in_any_service_directory() {
        let admin = tempfile::tempdir().unwrap();
        let vendor = tempfile::tempdir().unwrap();
        std::fs::write(
            vendor.path().join("nosh-auth"),
            "auth required pam_unix.so\n",
        )
        .unwrap();
        let directories = [admin.path(), vendor.path()];

        assert!(service_exists_in("nosh-auth", directories));
        assert!(!service_exists_in("other", directories));
        assert!(!service_exists_in("", directories));
        assert!(!service_exists_in("../nosh-auth", directories));
    }

    #[test]
    fn the_conversation_rejects_a_null_data_pointer() {
        let mut messages: *mut PamMessage = std::ptr::null_mut();
        let mut responses: *mut PamResponse = std::ptr::null_mut();
        let code = unsafe { conversation(1, &mut messages, &mut responses, std::ptr::null_mut()) };
        assert_eq!(code, PAM_CONV_ERR);
    }

    #[test]
    fn the_password_buffer_is_allocated_once_at_its_final_size() {
        let buffer = nul_terminated(b"hunter2");
        assert_eq!(buffer.as_slice(), b"hunter2\0");
        assert_eq!(buffer.capacity(), buffer.len());
    }

    fn test_data(password: &[u8]) -> *mut ConversationData {
        Box::into_raw(Box::new(ConversationData {
            username: CString::new("user").unwrap(),
            password: nul_terminated(password),
            password_answered: Cell::new(false),
            username_answered: Cell::new(false),
            messages: RefCell::new(Vec::new()),
        }))
    }

    #[test]
    fn the_first_password_prompt_is_answered() {
        let data = test_data(b"hunter2");
        let mut messages = [PamMessage {
            msg_style: PAM_PROMPT_ECHO_OFF,
            msg: std::ptr::null(),
        }];
        let mut pointers: Vec<*mut PamMessage> =
            messages.iter_mut().map(|entry| entry as *mut _).collect();
        let mut responses: *mut PamResponse = std::ptr::null_mut();

        let code = unsafe { conversation(1, pointers.as_mut_ptr(), &mut responses, data.cast()) };
        assert_eq!(code, PAM_SUCCESS);

        let answers = unsafe { std::slice::from_raw_parts(responses, 1) };
        let answer = unsafe { CStr::from_ptr(answers[0].resp) };
        assert_eq!(answer.to_bytes(), b"hunter2");

        // PAM frees the response array with `free` too, so the test does the same.
        unsafe { libc::free(answers[0].resp.cast()) };
        unsafe { libc::free(responses.cast()) };
        unsafe { drop(Box::from_raw(data)) };
    }

    #[test]
    fn a_second_password_prompt_is_refused() {
        let data = test_data(b"hunter2");
        let mut messages = [
            PamMessage {
                msg_style: PAM_PROMPT_ECHO_OFF,
                msg: std::ptr::null(),
            },
            PamMessage {
                msg_style: PAM_PROMPT_ECHO_OFF,
                msg: std::ptr::null(),
            },
        ];
        let mut pointers: Vec<*mut PamMessage> =
            messages.iter_mut().map(|entry| entry as *mut _).collect();
        let mut responses: *mut PamResponse = std::ptr::null_mut();

        let code = unsafe { conversation(2, pointers.as_mut_ptr(), &mut responses, data.cast()) };
        assert_eq!(code, PAM_CONV_ERR);
        unsafe { drop(Box::from_raw(data)) };
    }

    #[test]
    fn informational_messages_do_not_use_the_password_prompt() {
        let data = test_data(b"hunter2");
        let mut messages = [
            PamMessage {
                msg_style: PAM_TEXT_INFO,
                msg: std::ptr::null(),
            },
            PamMessage {
                msg_style: PAM_PROMPT_ECHO_OFF,
                msg: std::ptr::null(),
            },
        ];
        let mut pointers: Vec<*mut PamMessage> =
            messages.iter_mut().map(|entry| entry as *mut _).collect();
        let mut responses: *mut PamResponse = std::ptr::null_mut();

        let code = unsafe { conversation(2, pointers.as_mut_ptr(), &mut responses, data.cast()) };
        assert_eq!(code, PAM_SUCCESS);

        let answers = unsafe { std::slice::from_raw_parts(responses, 2) };
        assert!(answers[0].resp.is_null());
        unsafe { libc::free(answers[1].resp.cast()) };
        unsafe { libc::free(responses.cast()) };
        unsafe { drop(Box::from_raw(data)) };
    }

    fn run(
        data: *mut ConversationData,
        messages: &mut [PamMessage],
    ) -> (c_int, Vec<Option<Vec<u8>>>) {
        let mut pointers: Vec<*mut PamMessage> =
            messages.iter_mut().map(|entry| entry as *mut _).collect();
        let mut responses: *mut PamResponse = std::ptr::null_mut();
        let code = unsafe {
            conversation(
                pointers.len() as c_int,
                pointers.as_mut_ptr(),
                &mut responses,
                data.cast(),
            )
        };
        let mut texts = Vec::new();
        if code == PAM_SUCCESS {
            let answers = unsafe { std::slice::from_raw_parts(responses, pointers.len()) };
            for answer in answers {
                if answer.resp.is_null() {
                    texts.push(None);
                } else {
                    texts.push(Some(
                        unsafe { CStr::from_ptr(answer.resp) }.to_bytes().to_vec(),
                    ));
                    unsafe { libc::free(answer.resp.cast()) };
                }
            }
            unsafe { libc::free(responses.cast()) };
        }
        (code, texts)
    }

    #[test]
    fn a_login_prompt_is_answered_with_the_user_name() {
        let data = test_data(b"hunter2");
        let mut messages = [PamMessage {
            msg_style: PAM_PROMPT_ECHO_ON,
            msg: c"login: ".as_ptr(),
        }];
        let (code, answers) = run(data, &mut messages);
        assert_eq!(code, PAM_SUCCESS);
        assert_eq!(answers, vec![Some(b"user".to_vec())]);
        unsafe { drop(Box::from_raw(data)) };
    }

    #[test]
    fn other_visible_prompts_are_refused() {
        for prompt in [c"Verification code: ".as_ptr(), std::ptr::null()] {
            let data = test_data(b"hunter2");
            let mut messages = [PamMessage {
                msg_style: PAM_PROMPT_ECHO_ON,
                msg: prompt,
            }];
            let (code, _) = run(data, &mut messages);
            assert_eq!(code, PAM_CONV_ERR);
            unsafe { drop(Box::from_raw(data)) };
        }
    }

    #[test]
    fn informational_and_error_texts_are_recorded() {
        let data = test_data(b"hunter2");
        let mut messages = [
            PamMessage {
                msg_style: PAM_TEXT_INFO,
                msg: c"Place your finger on the reader".as_ptr(),
            },
            PamMessage {
                msg_style: PAM_ERROR_MSG,
                msg: c"Account locked ".as_ptr(),
            },
            PamMessage {
                msg_style: PAM_TEXT_INFO,
                msg: std::ptr::null(),
            },
        ];
        let (code, answers) = run(data, &mut messages);
        assert_eq!(code, PAM_SUCCESS);
        assert_eq!(answers, vec![None, None, None]);

        let data = unsafe { Box::from_raw(data) };
        assert_eq!(
            *data.messages.borrow(),
            ["Place your finger on the reader", "Account locked"]
        );
    }

    #[test]
    fn an_unknown_message_style_is_refused() {
        let data = test_data(b"hunter2");
        let mut messages = [PamMessage {
            msg_style: 99,
            msg: std::ptr::null(),
        }];
        let (code, _) = run(data, &mut messages);
        assert_eq!(code, PAM_CONV_ERR);
        unsafe { drop(Box::from_raw(data)) };
    }

    #[test]
    #[ignore = "needs a PAM service and the current user"]
    fn a_wrong_password_is_rejected() {
        if !available() || !service_exists("login") {
            return;
        }
        let user = std::env::var("USER").unwrap_or_else(|_| "nobody".to_string());
        let result = authenticate("login", &user, b"nosh-not-a-password", &mut Vec::new());
        assert!(result.is_err());
    }
}
