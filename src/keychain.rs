//! Generic passwords in the macOS keychain.
//!
//! Linking Security and CoreFoundation would map and initialize them in every
//! process, and macOS never gives that memory back. Each call here opens them
//! instead, so a run that uses no keychain item never loads them.

use std::ffi::{c_char, c_void, CStr};
use std::ptr::{null, null_mut};

pub(crate) const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
const ERR_SEC_DUPLICATE_ITEM: i32 = -25299;
const ERR_SEC_NOT_AVAILABLE: i32 = -25291;
const ERR_SEC_PARAM: i32 = -50;
const UTF8: u32 = 0x0800_0100;

const SECURITY: &CStr = c"/System/Library/Frameworks/Security.framework/Security";
const CORE_FOUNDATION: &CStr =
    c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation";

type Ref = *const c_void;

/// The `OSStatus` of a failed keychain call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Status(pub(crate) i32);

pub(crate) fn read(service: &str, account: &str) -> Result<Vec<u8>, Status> {
    let api = Api::open()?;
    let (service, account) = (api.string(service)?, api.string(account)?);
    let mut query = api.item(&service, &account).to_vec();
    query.push((api.return_data, api.yes));
    let found = api.find(&query)?;
    // SAFETY: `found` is a live object owned by this call.
    if unsafe { (api.type_id)(found.object) != (api.data_type)() } {
        return Err(Status(ERR_SEC_PARAM));
    }
    Ok(api.bytes(&found))
}

/// Create the item, or replace its value when it already exists.
pub(crate) fn save(service: &str, account: &str, value: &[u8]) -> Result<(), Status> {
    let api = Api::open()?;
    let (service, account) = (api.string(service)?, api.string(account)?);
    let value = api.data(value)?;
    let item = api.item(&service, &account);
    let value = (api.value_data, value.object);
    let mut new = item.to_vec();
    new.push(value);
    let new = api.dictionary(&new)?;
    // SAFETY: the dictionary is live, and a null result pointer asks for no result.
    let status = unsafe { (api.item_add)(new.object, null_mut()) };
    if status != ERR_SEC_DUPLICATE_ITEM {
        return check(status);
    }
    let (query, update) = (api.dictionary(&item)?, api.dictionary(&[value])?);
    // SAFETY: both dictionaries are live for the call.
    check(unsafe { (api.item_update)(query.object, update.object) })
}

/// The account of every item stored under `service`.
pub(crate) fn accounts(service: &str) -> Result<Vec<String>, Status> {
    let api = Api::open()?;
    let service = api.string(service)?;
    let found = api.find(&[
        (api.class, api.generic_password),
        (api.return_attributes, api.yes),
        (api.match_limit, api.match_limit_all),
        (api.attr_service, service.object),
    ])?;
    // SAFETY: `found` is live; its members are borrowed from it and only read
    // after their type is checked.
    unsafe {
        if (api.type_id)(found.object) != (api.array_type)() {
            return Err(Status(ERR_SEC_PARAM));
        }
        (0..(api.array_count)(found.object))
            .map(|index| {
                let attributes = (api.array_get)(found.object, index);
                let account = (api.dictionary_get)(attributes, api.attr_account);
                if account.is_null() || (api.type_id)(account) != (api.string_type)() {
                    return Err(Status(ERR_SEC_PARAM));
                }
                let bytes = api.own((api.string_encode)(null(), account, UTF8, 0))?;
                String::from_utf8(api.bytes(&bytes)).map_err(|_| Status(ERR_SEC_PARAM))
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) fn delete(service: &str, account: &str) -> Result<(), Status> {
    let api = Api::open()?;
    let (service, account) = (api.string(service)?, api.string(account)?);
    let query = api.dictionary(&api.item(&service, &account))?;
    let symbol = api._libraries[0].symbol(c"SecItemDelete")?;
    // SAFETY: the signature matches Apple's header and the dictionary is live.
    check(unsafe {
        std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Ref) -> i32>(symbol)(query.object)
    })
}

fn check(status: i32) -> Result<(), Status> {
    match status {
        0 => Ok(()),
        code => Err(Status(code)),
    }
}

struct Library(*mut c_void);

impl Library {
    fn open(path: &CStr) -> Result<Self, Status> {
        // SAFETY: the path is a NUL-terminated system framework path.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(Status(ERR_SEC_NOT_AVAILABLE));
        }
        Ok(Self(handle))
    }

    fn symbol(&self, name: &CStr) -> Result<*mut c_void, Status> {
        // SAFETY: the handle is open and the name is NUL-terminated.
        let symbol = unsafe { libc::dlsym(self.0, name.as_ptr().cast::<c_char>()) };
        if symbol.is_null() {
            return Err(Status(ERR_SEC_NOT_AVAILABLE));
        }
        Ok(symbol)
    }

    /// The object held by an exported `CFTypeRef` constant.
    fn constant(&self, name: &CStr) -> Result<Ref, Status> {
        // SAFETY: callers name only exported constants of pointer type.
        self.symbol(name)
            .map(|symbol| unsafe { *symbol.cast::<Ref>() })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: the handle came from `dlopen` and is closed once.
        unsafe { libc::dlclose(self.0) };
    }
}

/// A CoreFoundation object released on drop.
struct Owned<'a> {
    api: &'a Api,
    object: Ref,
}

impl Drop for Owned<'_> {
    fn drop(&mut self) {
        // SAFETY: this value owns one reference to a non-null object.
        unsafe { (self.api.release)(self.object) };
    }
}

type SecItemCopyMatching = unsafe extern "C" fn(Ref, *mut Ref) -> i32;
type SecItemAdd = unsafe extern "C" fn(Ref, *mut Ref) -> i32;
type SecItemUpdate = unsafe extern "C" fn(Ref, Ref) -> i32;
type CFRelease = unsafe extern "C" fn(Ref);
type CFGetTypeID = unsafe extern "C" fn(Ref) -> usize;
type CFDataGetTypeID = unsafe extern "C" fn() -> usize;
type CFArrayGetTypeID = unsafe extern "C" fn() -> usize;
type CFStringGetTypeID = unsafe extern "C" fn() -> usize;
type CFDataCreate = unsafe extern "C" fn(Ref, *const u8, isize) -> Ref;
type CFDataGetLength = unsafe extern "C" fn(Ref) -> isize;
type CFDataGetBytePtr = unsafe extern "C" fn(Ref) -> *const u8;
type CFStringCreateWithBytes = unsafe extern "C" fn(Ref, *const u8, isize, u32, u8) -> Ref;
type CFStringCreateExternalRepresentation = unsafe extern "C" fn(Ref, Ref, u32, u8) -> Ref;
type CFDictionaryCreate = unsafe extern "C" fn(Ref, *const Ref, *const Ref, isize, Ref, Ref) -> Ref;
type CFDictionaryGetValue = unsafe extern "C" fn(Ref, Ref) -> Ref;
type CFArrayGetCount = unsafe extern "C" fn(Ref) -> isize;
type CFArrayGetValueAtIndex = unsafe extern "C" fn(Ref, isize) -> Ref;

struct Api {
    item_find: SecItemCopyMatching,
    item_add: SecItemAdd,
    item_update: SecItemUpdate,
    release: CFRelease,
    type_id: CFGetTypeID,
    data_type: CFDataGetTypeID,
    array_type: CFArrayGetTypeID,
    string_type: CFStringGetTypeID,
    data_new: CFDataCreate,
    data_len: CFDataGetLength,
    data_bytes: CFDataGetBytePtr,
    string_new: CFStringCreateWithBytes,
    string_encode: CFStringCreateExternalRepresentation,
    dictionary_new: CFDictionaryCreate,
    dictionary_get: CFDictionaryGetValue,
    array_count: CFArrayGetCount,
    array_get: CFArrayGetValueAtIndex,
    class: Ref,
    generic_password: Ref,
    attr_service: Ref,
    attr_account: Ref,
    value_data: Ref,
    return_data: Ref,
    return_attributes: Ref,
    match_limit: Ref,
    match_limit_all: Ref,
    yes: Ref,
    key_callbacks: Ref,
    value_callbacks: Ref,
    /// Keep both libraries open until the last use of their symbols.
    _libraries: [Library; 2],
}

impl Api {
    fn open() -> Result<Self, Status> {
        use std::mem::transmute;

        let security = Library::open(SECURITY)?;
        let core = Library::open(CORE_FOUNDATION)?;
        Ok(Self {
            // SAFETY: each signature matches the declaration in Apple's headers.
            item_find: unsafe {
                transmute::<*mut c_void, SecItemCopyMatching>(
                    security.symbol(c"SecItemCopyMatching")?,
                )
            },
            item_add: unsafe {
                transmute::<*mut c_void, SecItemAdd>(security.symbol(c"SecItemAdd")?)
            },
            item_update: unsafe {
                transmute::<*mut c_void, SecItemUpdate>(security.symbol(c"SecItemUpdate")?)
            },
            release: unsafe { transmute::<*mut c_void, CFRelease>(core.symbol(c"CFRelease")?) },
            type_id: unsafe { transmute::<*mut c_void, CFGetTypeID>(core.symbol(c"CFGetTypeID")?) },
            data_type: unsafe {
                transmute::<*mut c_void, CFDataGetTypeID>(core.symbol(c"CFDataGetTypeID")?)
            },
            array_type: unsafe {
                transmute::<*mut c_void, CFArrayGetTypeID>(core.symbol(c"CFArrayGetTypeID")?)
            },
            string_type: unsafe {
                transmute::<*mut c_void, CFStringGetTypeID>(core.symbol(c"CFStringGetTypeID")?)
            },
            data_new: unsafe {
                transmute::<*mut c_void, CFDataCreate>(core.symbol(c"CFDataCreate")?)
            },
            data_len: unsafe {
                transmute::<*mut c_void, CFDataGetLength>(core.symbol(c"CFDataGetLength")?)
            },
            data_bytes: unsafe {
                transmute::<*mut c_void, CFDataGetBytePtr>(core.symbol(c"CFDataGetBytePtr")?)
            },
            string_new: unsafe {
                transmute::<*mut c_void, CFStringCreateWithBytes>(
                    core.symbol(c"CFStringCreateWithBytes")?,
                )
            },
            string_encode: unsafe {
                transmute::<*mut c_void, CFStringCreateExternalRepresentation>(
                    core.symbol(c"CFStringCreateExternalRepresentation")?,
                )
            },
            dictionary_new: unsafe {
                transmute::<*mut c_void, CFDictionaryCreate>(core.symbol(c"CFDictionaryCreate")?)
            },
            dictionary_get: unsafe {
                transmute::<*mut c_void, CFDictionaryGetValue>(
                    core.symbol(c"CFDictionaryGetValue")?,
                )
            },
            array_count: unsafe {
                transmute::<*mut c_void, CFArrayGetCount>(core.symbol(c"CFArrayGetCount")?)
            },
            array_get: unsafe {
                transmute::<*mut c_void, CFArrayGetValueAtIndex>(
                    core.symbol(c"CFArrayGetValueAtIndex")?,
                )
            },
            class: security.constant(c"kSecClass")?,
            generic_password: security.constant(c"kSecClassGenericPassword")?,
            attr_service: security.constant(c"kSecAttrService")?,
            attr_account: security.constant(c"kSecAttrAccount")?,
            value_data: security.constant(c"kSecValueData")?,
            return_data: security.constant(c"kSecReturnData")?,
            return_attributes: security.constant(c"kSecReturnAttributes")?,
            match_limit: security.constant(c"kSecMatchLimit")?,
            match_limit_all: security.constant(c"kSecMatchLimitAll")?,
            yes: core.constant(c"kCFBooleanTrue")?,
            key_callbacks: core.symbol(c"kCFTypeDictionaryKeyCallBacks")?,
            value_callbacks: core.symbol(c"kCFTypeDictionaryValueCallBacks")?,
            _libraries: [security, core],
        })
    }

    fn own(&self, object: Ref) -> Result<Owned<'_>, Status> {
        if object.is_null() {
            return Err(Status(ERR_SEC_PARAM));
        }
        Ok(Owned { api: self, object })
    }

    fn string(&self, value: &str) -> Result<Owned<'_>, Status> {
        // SAFETY: the pointer and length describe `value`, which the call copies.
        self.own(unsafe {
            (self.string_new)(null(), value.as_ptr(), value.len() as isize, UTF8, 0)
        })
    }

    fn data(&self, value: &[u8]) -> Result<Owned<'_>, Status> {
        // SAFETY: the pointer and length describe `value`, which the call copies.
        self.own(unsafe { (self.data_new)(null(), value.as_ptr(), value.len() as isize) })
    }

    /// Copy the contents of a `CFData`.
    fn bytes(&self, data: &Owned<'_>) -> Vec<u8> {
        // SAFETY: callers pass a live `CFData`; an empty one may have no buffer.
        unsafe {
            match (self.data_len)(data.object) {
                0 => Vec::new(),
                len => std::slice::from_raw_parts((self.data_bytes)(data.object), len as usize)
                    .to_vec(),
            }
        }
    }

    fn item(&self, service: &Owned<'_>, account: &Owned<'_>) -> [(Ref, Ref); 3] {
        [
            (self.class, self.generic_password),
            (self.attr_service, service.object),
            (self.attr_account, account.object),
        ]
    }

    /// The dictionary retains its members.
    fn dictionary(&self, entries: &[(Ref, Ref)]) -> Result<Owned<'_>, Status> {
        let (keys, values): (Vec<Ref>, Vec<Ref>) = entries.iter().copied().unzip();
        // SAFETY: both arrays hold `entries.len()` live objects.
        self.own(unsafe {
            (self.dictionary_new)(
                null(),
                keys.as_ptr(),
                values.as_ptr(),
                entries.len() as isize,
                self.key_callbacks,
                self.value_callbacks,
            )
        })
    }

    fn find(&self, query: &[(Ref, Ref)]) -> Result<Owned<'_>, Status> {
        let query = self.dictionary(query)?;
        let mut found = null();
        // SAFETY: the dictionary is live and `found` receives an owned object.
        check(unsafe { (self.item_find)(query.object, &mut found) })?;
        self.own(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolves every symbol and round-trips values without touching a keychain.
    #[test]
    fn frameworks_open_repeatedly_and_carry_values() {
        for _ in 0..2 {
            let api = Api::open().unwrap();
            for value in ["", "codex:round/trip", "clé \u{1f511}"] {
                let data = api.data(value.as_bytes()).unwrap();
                assert_eq!(api.bytes(&data), value.as_bytes());
                let string = api.string(value).unwrap();
                let entries = api
                    .dictionary(&[(api.attr_account, string.object)])
                    .unwrap();
                // SAFETY: the dictionary holds the string for the whole block.
                let encoded = unsafe {
                    let held = (api.dictionary_get)(entries.object, api.attr_account);
                    api.own((api.string_encode)(null(), held, UTF8, 0)).unwrap()
                };
                assert_eq!(api.bytes(&encoded), value.as_bytes());
            }
        }
    }
}
