-- DEV-3562: the AWS proxy for Europe is in Frankfurt, not Ireland. Region and
-- weight are kept. A pin to the old name fails this on its foreign key.
SET LOCAL lock_timeout = '5s';

UPDATE engine_proxy_backends SET backend = 'aws-eu-central-1' WHERE backend = 'aws-eu-west-1';
