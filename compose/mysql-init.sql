-- A test user that can only create, use and drop `tenancy_test_*` databases. `_` is a wildcard
-- in a grant, so it's escaped.
CREATE USER 'tenancy_test'@'%' IDENTIFIED BY 'tenancy';
GRANT ALL PRIVILEGES ON `tenancy\_test\_%`.* TO 'tenancy_test'@'%';
