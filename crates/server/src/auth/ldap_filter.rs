//! LDAP filters for resolving app audiences by name. Kept outside the `kerberos` feature
//! so the filters are tested on every build.

/// RFC 4515 escaping of a filter value. Every byte that could end or widen the
/// assertion is escaped, so a name can never add a clause.
pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '*' | '(' | ')' | '\\' | '\0' => out.push_str(&format!("\\{:02x}", c as u32)),
            other => out.push(other),
        }
    }
    out
}

/// An enabled or disabled person by UPN (`name@domain`) or sAMAccountName (optionally
/// `DOMAIN\name`). `None` for an empty or malformed name.
pub fn user_filter(query: &str) -> Option<String> {
    let query = query.trim();
    let account = query.rsplit_once('\\').map_or(query, |(_, a)| a);
    if account.is_empty() || account.contains(['/', '\\']) {
        return None;
    }
    let selector = if account.contains('@') {
        format!("userPrincipalName={}", escape(account))
    } else {
        format!("sAMAccountName={}", escape(account))
    };
    Some(format!(
        "(&(objectCategory=person)(objectClass=user)({selector}))"
    ))
}

/// A security group by common name or sAMAccountName.
pub fn group_filter(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = escape(name);
    Some(format!(
        "(&(objectClass=group)(groupType:1.2.840.113556.1.4.803:=2147483648)(|(cn={value})(sAMAccountName={value})))"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_widen_a_filter() {
        assert_eq!(escape("a*(b)\\c"), "a\\2a\\28b\\29\\5cc");
        assert_eq!(escape("Zo\u{eb}*"), "Zo\u{eb}\\2a");
        assert_eq!(
            user_filter("carol@contoso.com").unwrap(),
            "(&(objectCategory=person)(objectClass=user)(userPrincipalName=carol@contoso.com))"
        );
        assert_eq!(
            user_filter("CONTOSO\\carol").unwrap(),
            "(&(objectCategory=person)(objectClass=user)(sAMAccountName=carol))"
        );
        let hostile = user_filter("x)(objectClass=*").unwrap();
        assert!(hostile.contains("sAMAccountName=x\\29\\28objectClass=\\2a"));
        assert!(user_filter("  ").is_none());
        assert!(user_filter("a/b").is_none());
        let group = group_filter("sg-fi*").unwrap();
        assert!(group.contains("(groupType:1.2.840.113556.1.4.803:=2147483648)"));
        assert!(group.contains("(cn=sg-fi\\2a)"));
        assert!(group_filter("").is_none());
    }
}
