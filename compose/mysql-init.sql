-- A test user that can only create, use and drop `tenancy_test_*` databases. `_` is a wildcard
-- in a grant, so it's escaped.
CREATE USER 'tenancy_test'@'%' IDENTIFIED BY 'tenancy';
GRANT ALL PRIVILEGES ON `tenancy\_test\_%`.* TO 'tenancy_test'@'%';
-- Per-tenant MySQL users (`mysql_tenant_users`): create accounts, and pass on the privileges on
-- those databases. The tests name every account `tenancy_test_u…`.
GRANT CREATE USER ON *.* TO 'tenancy_test'@'%';
GRANT ALL PRIVILEGES ON `tenancy\_test\_%`.* TO 'tenancy_test'@'%' WITH GRANT OPTION;
-- Binary logging is on in this image: let a user without SUPER create the triggers some tests
-- use to make a write fail.
SET PERSIST log_bin_trust_function_creators = 1;
