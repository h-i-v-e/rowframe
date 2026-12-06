SELECT tenant_id, email, display_name
FROM account_membership
WHERE tenant_id = :tenant_id AND email = :email AND :tenant_id = tenant_id
