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
    let symbol = api.libraries[0].symbol(c"SecItemDelete")?;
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

macro_rules! api {
    (
        libraries $security:ident $core:ident;
        functions { $($function:ident: $function_library:ident $function_name:literal $signature:ty,)* }
        constants { $($constant:ident: $constant_library:ident $constant_name:literal,)* }
    ) => {
        struct Api {
            $($function: $signature,)*
            $($constant: Ref,)*
            key_callbacks: Ref,
            value_callbacks: Ref,
            /// Security, then CoreFoundation; held open while the symbols are in use.
            #[allow(dead_code)]
            libraries: [Library; 2],
        }

        impl Api {
            fn open() -> Result<Self, Status> {
                let $security = Library::open(SECURITY)?;
                let $core = Library::open(CORE_FOUNDATION)?;
                Ok(Self {
                    // SAFETY: each signature matches the declaration in Apple's headers.
                    $($function: unsafe {
                        std::mem::transmute::<*mut c_void, $signature>(
                            $function_library.symbol($function_name)?,
                        )
                    },)*
                    $($constant: $constant_library.constant($constant_name)?,)*
                    key_callbacks: $core.symbol(c"kCFTypeDictionaryKeyCallBacks")?,
                    value_callbacks: $core.symbol(c"kCFTypeDictionaryValueCallBacks")?,
                    libraries: [$security, $core],
                })
            }
        }
    };
}

api! {
    libraries security core;
    functions {
        item_find: security c"SecItemCopyMatching" unsafe extern "C" fn(Ref, *mut Ref) -> i32,
        item_add: security c"SecItemAdd" unsafe extern "C" fn(Ref, *mut Ref) -> i32,
        item_update: security c"SecItemUpdate" unsafe extern "C" fn(Ref, Ref) -> i32,
        release: core c"CFRelease" unsafe extern "C" fn(Ref),
        type_id: core c"CFGetTypeID" unsafe extern "C" fn(Ref) -> usize,
        data_type: core c"CFDataGetTypeID" unsafe extern "C" fn() -> usize,
        array_type: core c"CFArrayGetTypeID" unsafe extern "C" fn() -> usize,
        string_type: core c"CFStringGetTypeID" unsafe extern "C" fn() -> usize,
        data_new: core c"CFDataCreate" unsafe extern "C" fn(Ref, *const u8, isize) -> Ref,
        data_len: core c"CFDataGetLength" unsafe extern "C" fn(Ref) -> isize,
        data_bytes: core c"CFDataGetBytePtr" unsafe extern "C" fn(Ref) -> *const u8,
        string_new: core c"CFStringCreateWithBytes"
            unsafe extern "C" fn(Ref, *const u8, isize, u32, u8) -> Ref,
        string_encode: core c"CFStringCreateExternalRepresentation"
            unsafe extern "C" fn(Ref, Ref, u32, u8) -> Ref,
        dictionary_new: core c"CFDictionaryCreate"
            unsafe extern "C" fn(Ref, *const Ref, *const Ref, isize, Ref, Ref) -> Ref,
        dictionary_get: core c"CFDictionaryGetValue" unsafe extern "C" fn(Ref, Ref) -> Ref,
        array_count: core c"CFArrayGetCount" unsafe extern "C" fn(Ref) -> isize,
        array_get: core c"CFArrayGetValueAtIndex" unsafe extern "C" fn(Ref, isize) -> Ref,
    }
    constants {
        class: security c"kSecClass",
        generic_password: security c"kSecClassGenericPassword",
        attr_service: security c"kSecAttrService",
        attr_account: security c"kSecAttrAccount",
        value_data: security c"kSecValueData",
        return_data: security c"kSecReturnData",
        return_attributes: security c"kSecReturnAttributes",
        match_limit: security c"kSecMatchLimit",
        match_limit_all: security c"kSecMatchLimitAll",
        yes: core c"kCFBooleanTrue",
    }
}

impl Api {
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
