use objc2_core_foundation::{
    CFArray, CFData, CFDictionary, CFRetained, CFString, CFType, kCFBooleanTrue,
};
use objc2_security::{
    SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate, errSecDuplicateItem,
    errSecItemNotFound, errSecSuccess, errSecUserCanceled, kSecAttrAccount, kSecAttrServer,
    kSecClass, kSecClassInternetPassword, kSecMatchLimit, kSecMatchLimitAll, kSecReturnAttributes,
    kSecReturnData, kSecValueData,
};
use parking_lot::Mutex;
use std::ptr;

static KEYCHAIN_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainOperation {
    Read,
    Update,
    Create,
    Delete,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum KeychainError {
    #[error("Keychain access was cancelled.")]
    UserCanceled { operation: KeychainOperation },
    #[error("keychain {operation:?} failed with OSStatus {status}")]
    Security {
        operation: KeychainOperation,
        status: i32,
    },
    #[error("invalid keychain response: {0}")]
    InvalidResponse(&'static str),
}

pub fn write_credentials(
    server: &str,
    account: &str,
    password: &[u8],
) -> Result<(), KeychainError> {
    let server = CFString::from_str(server);
    let account = CFString::from_str(account);
    let password = CFData::from_bytes(password);
    let _guard = KEYCHAIN_LOCK.lock();

    let mut operation = KeychainOperation::Update;
    let mut status = update_account_credentials(&server, &account, &password);
    if status == errSecItemNotFound {
        operation = KeychainOperation::Create;
        status = add_credentials(&server, &account, &password);
        if status == errSecDuplicateItem {
            operation = KeychainOperation::Update;
            status = update_account_credentials(&server, &account, &password);
        }
    }
    check_status(operation, status)?;
    delete_other_accounts(&server, &account)
}

/// Atomically adds a Keychain item unless one with this server and account exists.
///
/// Returns `false` if the item exists, leaving its secret unchanged. Items for the
/// same server under a different account are not conflicts.
pub fn write_credentials_if_not_exists(
    server: &str,
    account: &str,
    password: &[u8],
) -> Result<bool, KeychainError> {
    let server = CFString::from_str(server);
    let account = CFString::from_str(account);
    let password = CFData::from_bytes(password);
    let _guard = KEYCHAIN_LOCK.lock();
    create_status(add_credentials(&server, &account, &password))
}

fn add_credentials(server: &CFString, account: &CFString, password: &CFData) -> i32 {
    // SAFETY: Reading immutable constants exported by the Security framework.
    let (class_key, server_key, account_key, data_key, internet_password) = unsafe {
        (
            kSecClass,
            kSecAttrServer,
            kSecAttrAccount,
            kSecValueData,
            kSecClassInternetPassword,
        )
    };
    let attributes = CFDictionary::<CFString, CFType>::from_slices(
        &[class_key, server_key, account_key, data_key],
        &[internet_password, server, account, password],
    );
    // SAFETY: The dictionary maps Security attribute keys to CF values, and a
    // null result pointer asks Security not to return the new item.
    unsafe { SecItemAdd(attributes.as_opaque(), ptr::null_mut()) }
}

/// Reads credentials by server, returning `None` when no item exists.
pub fn read_credentials(server: &str) -> Result<Option<(String, Vec<u8>)>, KeychainError> {
    let server = CFString::from_str(server);
    // SAFETY: Reading immutable constants exported by Core Foundation and Security.
    let (
        true_value,
        class_key,
        server_key,
        return_attributes_key,
        return_data_key,
        internet_password,
    ) = unsafe {
        (
            kCFBooleanTrue,
            kSecClass,
            kSecAttrServer,
            kSecReturnAttributes,
            kSecReturnData,
            kSecClassInternetPassword,
        )
    };
    let true_value = true_value.ok_or(KeychainError::InvalidResponse(
        "Core Foundation true value unavailable",
    ))?;
    let query = CFDictionary::<CFString, CFType>::from_slices(
        &[
            class_key,
            server_key,
            return_attributes_key,
            return_data_key,
        ],
        &[internet_password, &server, true_value, true_value],
    );
    let mut result = ptr::null();
    // SAFETY: The query maps Security attribute keys to CF values, and `result`
    // is a valid out-pointer.
    let status = unsafe { SecItemCopyMatching(query.as_opaque(), &mut result) };
    if !read_status(status)? {
        return Ok(None);
    }
    let result = ptr::NonNull::new(result.cast_mut())
        .ok_or(KeychainError::InvalidResponse("keychain returned no item"))?;
    // SAFETY: SecItemCopyMatching follows the Create rule, so we own this reference.
    let result = unsafe { CFRetained::from_raw(result) }
        .downcast::<CFDictionary>()
        .map_err(|_| KeychainError::InvalidResponse("keychain item was not a dictionary"))?;
    // SAFETY: Security returns CFType keys and values; each value is downcast below.
    let result = unsafe { result.cast_unchecked::<CFType, CFType>() };
    // SAFETY: Reading immutable constants exported by the Security framework.
    let (account_key, data_key) = unsafe { (kSecAttrAccount, kSecValueData) };
    let account = result
        .get(account_key)
        .ok_or(KeychainError::InvalidResponse(
            "account was missing from keychain item",
        ))?
        .downcast::<CFString>()
        .map_err(|_| KeychainError::InvalidResponse("account was not a string"))?;
    let password = result
        .get(data_key)
        .ok_or(KeychainError::InvalidResponse(
            "password was missing from keychain item",
        ))?
        .downcast::<CFData>()
        .map_err(|_| KeychainError::InvalidResponse("password was not data"))?;
    Ok(Some((account.to_string(), password.to_vec())))
}

pub fn delete_credentials(server: &str) -> Result<(), KeychainError> {
    let server = CFString::from_str(server);
    let _guard = KEYCHAIN_LOCK.lock();
    let status = delete_matching_credentials(&server, None);
    check_status(KeychainOperation::Delete, status)
}

fn update_account_query(
    server: &CFString,
    account: &CFString,
) -> CFRetained<CFDictionary<CFString, CFType>> {
    // SAFETY: Reading immutable constants exported by the Security framework.
    let (class_key, server_key, account_key, internet_password) = unsafe {
        (
            kSecClass,
            kSecAttrServer,
            kSecAttrAccount,
            kSecClassInternetPassword,
        )
    };
    CFDictionary::from_slices(
        &[class_key, server_key, account_key],
        &[internet_password, server, account],
    )
}

fn update_account_credentials(server: &CFString, account: &CFString, password: &CFData) -> i32 {
    let query = update_account_query(server, account);
    // SAFETY: Reading an immutable constant exported by the Security framework.
    let data_key = unsafe { kSecValueData };
    let attributes = CFDictionary::<CFString, CFType>::from_slices(&[data_key], &[password]);
    // SAFETY: Both dictionaries map Security attribute keys to CF values.
    unsafe { SecItemUpdate(query.as_opaque(), attributes.as_opaque()) }
}

fn delete_other_accounts(server: &CFString, keep_account: &CFString) -> Result<(), KeychainError> {
    // SAFETY: Reading immutable constants exported by Core Foundation and Security.
    let (
        true_value,
        class_key,
        server_key,
        match_limit_key,
        match_limit_all,
        return_attributes_key,
        internet_password,
    ) = unsafe {
        (
            kCFBooleanTrue,
            kSecClass,
            kSecAttrServer,
            kSecMatchLimit,
            kSecMatchLimitAll,
            kSecReturnAttributes,
            kSecClassInternetPassword,
        )
    };
    let true_value = true_value.ok_or(KeychainError::InvalidResponse(
        "Core Foundation true value unavailable",
    ))?;
    let query = CFDictionary::<CFString, CFType>::from_slices(
        &[
            class_key,
            server_key,
            match_limit_key,
            return_attributes_key,
        ],
        &[internet_password, server, match_limit_all, true_value],
    );
    let mut result = ptr::null();
    // SAFETY: The query maps Security attribute keys to CF values, and `result`
    // is a valid out-pointer.
    let status = unsafe { SecItemCopyMatching(query.as_opaque(), &mut result) };
    if !read_status(status)? {
        return Ok(());
    }
    let result = ptr::NonNull::new(result.cast_mut())
        .ok_or(KeychainError::InvalidResponse("keychain returned no item"))?;
    // SAFETY: SecItemCopyMatching follows the Create rule, so we own this reference.
    let items = unsafe { CFRetained::from_raw(result) }
        .downcast::<CFArray>()
        .map_err(|_| KeychainError::InvalidResponse("keychain items were not an array"))?;
    // SAFETY: Security returns CFType elements; each item is downcast below.
    let items: CFRetained<CFArray<CFType>> = unsafe { CFRetained::cast_unchecked(items) };
    for item in items.iter() {
        let item = item
            .downcast::<CFDictionary>()
            .map_err(|_| KeychainError::InvalidResponse("keychain item was not a dictionary"))?;
        // SAFETY: Security returns CFType keys and values; each value is downcast when read.
        let item = unsafe { item.cast_unchecked::<CFType, CFType>() };
        if let Some(account) = stale_account_in_item(&item, keep_account)? {
            let status = delete_matching_credentials(server, Some(&account));
            delete_stale_status(status)?;
        }
    }
    Ok(())
}

fn stale_account_in_item(
    item: &CFDictionary<CFType, CFType>,
    keep_account: &CFString,
) -> Result<Option<CFRetained<CFString>>, KeychainError> {
    // SAFETY: Reading an immutable constant exported by the Security framework.
    let account_key = unsafe { kSecAttrAccount };
    // macOS omits `kSecAttrAccount` from returned attributes when the stored account is empty.
    let account = match item.get(account_key) {
        Some(value) => value
            .downcast::<CFString>()
            .map_err(|_| KeychainError::InvalidResponse("account was not a string"))?,
        None => CFString::from_static_str(""),
    };
    if &*account == keep_account {
        Ok(None)
    } else {
        Ok(Some(account))
    }
}

fn delete_query(
    server: &CFString,
    account: Option<&CFString>,
) -> CFRetained<CFDictionary<CFString, CFType>> {
    // SAFETY: Reading immutable constants exported by the Security framework.
    let (class_key, server_key, account_key, internet_password) = unsafe {
        (
            kSecClass,
            kSecAttrServer,
            kSecAttrAccount,
            kSecClassInternetPassword,
        )
    };
    let mut keys = [class_key, server_key, account_key, account_key];
    let mut values: [&CFType; 4] = [internet_password, server, server, server];
    let mut len = 2;
    if let Some(account) = account {
        keys[len] = account_key;
        values[len] = account;
        len += 1;
    }
    // On macOS file-based keychains, `SecItemDelete` deletes at most one item
    // unless `kSecMatchLimitAll` is requested. On iOS, `SecItemDelete` deletes
    // all matching items by default and rejects `kSecMatchLimit`.
    #[cfg(target_os = "macos")]
    {
        // SAFETY: Reading immutable constants exported by the Security framework.
        let (match_limit_key, match_limit_all) = unsafe { (kSecMatchLimit, kSecMatchLimitAll) };
        keys[len] = match_limit_key;
        values[len] = match_limit_all;
        len += 1;
    }
    CFDictionary::from_slices(&keys[..len], &values[..len])
}

fn delete_matching_credentials(server: &CFString, account: Option<&CFString>) -> i32 {
    let query = delete_query(server, account);
    // SAFETY: The query maps Security attribute keys to CF values.
    unsafe { SecItemDelete(query.as_opaque()) }
}

fn read_status(status: i32) -> Result<bool, KeychainError> {
    if status == errSecItemNotFound {
        Ok(false)
    } else {
        check_status(KeychainOperation::Read, status)?;
        Ok(true)
    }
}

fn create_status(status: i32) -> Result<bool, KeychainError> {
    if status == errSecDuplicateItem {
        Ok(false)
    } else {
        check_status(KeychainOperation::Create, status)?;
        Ok(true)
    }
}

fn delete_stale_status(status: i32) -> Result<(), KeychainError> {
    if status == errSecItemNotFound {
        Ok(())
    } else {
        check_status(KeychainOperation::Delete, status)
    }
}

fn check_status(operation: KeychainOperation, status: i32) -> Result<(), KeychainError> {
    if status == errSecSuccess {
        Ok(())
    } else if status == errSecUserCanceled {
        Err(KeychainError::UserCanceled { operation })
    } else {
        Err(KeychainError::Security { operation, status })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_security::errSecAuthFailed;

    #[test]
    fn read_distinguishes_absence_and_cancellation_from_errors() {
        assert!(read_status(errSecSuccess).unwrap());
        assert!(!read_status(errSecItemNotFound).unwrap());
        assert_eq!(
            read_status(errSecUserCanceled),
            Err(KeychainError::UserCanceled {
                operation: KeychainOperation::Read,
            })
        );
        assert_eq!(
            read_status(errSecAuthFailed),
            Err(KeychainError::Security {
                operation: KeychainOperation::Read,
                status: errSecAuthFailed,
            })
        );
    }

    #[test]
    fn platform_error_keeps_native_operation_and_status() {
        let error: anyhow::Error = check_status(KeychainOperation::Update, errSecAuthFailed)
            .unwrap_err()
            .into();
        assert_eq!(
            error.downcast_ref::<KeychainError>(),
            Some(&KeychainError::Security {
                operation: KeychainOperation::Update,
                status: errSecAuthFailed,
            })
        );
    }

    #[test]
    fn delete_preserves_macos_missing_item_error() {
        assert_eq!(
            check_status(KeychainOperation::Delete, errSecSuccess),
            Ok(())
        );
        for status in [errSecItemNotFound, errSecAuthFailed] {
            assert_eq!(
                check_status(KeychainOperation::Delete, status),
                Err(KeychainError::Security {
                    operation: KeychainOperation::Delete,
                    status,
                })
            );
        }
        assert_eq!(
            check_status(KeychainOperation::Delete, errSecUserCanceled),
            Err(KeychainError::UserCanceled {
                operation: KeychainOperation::Delete,
            })
        );
    }

    #[test]
    fn create_reports_existing_items_without_error() {
        assert_eq!(create_status(errSecSuccess), Ok(true));
        assert_eq!(create_status(errSecDuplicateItem), Ok(false));
        assert_eq!(
            create_status(errSecItemNotFound),
            Err(KeychainError::Security {
                operation: KeychainOperation::Create,
                status: errSecItemNotFound,
            })
        );
    }

    #[test]
    fn delete_stale_ignores_missing_item_and_preserves_other_errors() {
        assert_eq!(delete_stale_status(errSecSuccess), Ok(()));
        assert_eq!(delete_stale_status(errSecItemNotFound), Ok(()));
        assert_eq!(
            delete_stale_status(errSecUserCanceled),
            Err(KeychainError::UserCanceled {
                operation: KeychainOperation::Delete,
            })
        );
        assert_eq!(
            delete_stale_status(errSecAuthFailed),
            Err(KeychainError::Security {
                operation: KeychainOperation::Delete,
                status: errSecAuthFailed,
            })
        );
    }

    #[test]
    fn update_and_delete_queries_match_expected_attributes() {
        let server = CFString::from_str("com.example.gpui:test");
        let account = CFString::from_str("alice");
        // SAFETY: Reading immutable constants exported by the Security framework.
        let (class_key, server_key, account_key, match_limit_key, internet_password) = unsafe {
            (
                kSecClass,
                kSecAttrServer,
                kSecAttrAccount,
                kSecMatchLimit,
                kSecClassInternetPassword,
            )
        };
        let expected_class: &CFType = internet_password;
        let expected_server: &CFType = &server;
        let expected_account: &CFType = &account;

        let update = update_account_query(&server, &account);
        assert_eq!(update.len(), 3);
        assert_eq!(update.get(class_key).as_deref(), Some(expected_class));
        assert_eq!(update.get(server_key).as_deref(), Some(expected_server));
        assert_eq!(update.get(account_key).as_deref(), Some(expected_account));
        assert!(update.get(match_limit_key).is_none());

        let delete_all = delete_query(&server, None);
        assert_eq!(delete_all.get(class_key).as_deref(), Some(expected_class));
        assert_eq!(delete_all.get(server_key).as_deref(), Some(expected_server));
        assert!(delete_all.get(account_key).is_none());
        #[cfg(target_os = "macos")]
        {
            // SAFETY: Reading an immutable constant exported by the Security framework.
            let expected_limit: &CFType = unsafe { kSecMatchLimitAll };
            assert_eq!(delete_all.len(), 3);
            assert_eq!(
                delete_all.get(match_limit_key).as_deref(),
                Some(expected_limit)
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(delete_all.len(), 2);
            assert!(delete_all.get(match_limit_key).is_none());
        }

        let delete_one = delete_query(&server, Some(&account));
        assert_eq!(delete_one.get(class_key).as_deref(), Some(expected_class));
        assert_eq!(delete_one.get(server_key).as_deref(), Some(expected_server));
        assert_eq!(
            delete_one.get(account_key).as_deref(),
            Some(expected_account)
        );
        #[cfg(target_os = "macos")]
        {
            // SAFETY: Reading an immutable constant exported by the Security framework.
            let expected_limit: &CFType = unsafe { kSecMatchLimitAll };
            assert_eq!(delete_one.len(), 4);
            assert_eq!(
                delete_one.get(match_limit_key).as_deref(),
                Some(expected_limit)
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(delete_one.len(), 3);
            assert!(delete_one.get(match_limit_key).is_none());
        }
    }

    #[test]
    fn stale_account_in_item_distinguishes_matching_other_case_empty_and_invalid_accounts() {
        // SAFETY: Reading immutable constants exported by the Security framework.
        let (account_key, data_key) = unsafe { (kSecAttrAccount, kSecValueData) };
        let keep_bob = CFString::from_str("bob");
        let keep_alice = CFString::from_str("alice");
        let keep_frank = CFString::from_str("frank");
        let keep_empty = CFString::from_static_str("");
        let password = CFData::from_bytes(b"secret");

        let matching = CFDictionary::<CFType, CFType>::from_slices(&[account_key], &[&keep_bob]);
        assert_eq!(stale_account_in_item(&matching, &keep_bob), Ok(None));

        let other_account = CFString::from_str("carol");
        let other = CFDictionary::<CFType, CFType>::from_slices(&[account_key], &[&other_account]);
        assert_eq!(
            stale_account_in_item(&other, &keep_bob),
            Ok(Some(other_account))
        );

        let upper_alice = CFString::from_str("Alice");
        let different_case =
            CFDictionary::<CFType, CFType>::from_slices(&[account_key], &[&upper_alice]);
        assert_eq!(
            stale_account_in_item(&different_case, &keep_alice),
            Ok(Some(upper_alice))
        );

        let omitted_account =
            CFDictionary::<CFType, CFType>::from_slices(&[data_key], &[&password]);
        assert_eq!(
            stale_account_in_item(&omitted_account, &keep_frank),
            Ok(Some(CFString::from_static_str("")))
        );
        assert_eq!(
            stale_account_in_item(&omitted_account, &keep_empty),
            Ok(None)
        );

        let non_string_account =
            CFDictionary::<CFType, CFType>::from_slices(&[account_key], &[&password]);
        assert_eq!(
            stale_account_in_item(&non_string_account, &keep_bob),
            Err(KeychainError::InvalidResponse("account was not a string"))
        );
    }
}
