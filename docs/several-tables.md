# Search a WordPress site or a shop

A post or product has its texts in several tables of the database. Make a view that puts them together, with one row for each, and `talonsearch serve` reads it every minute. It only needs a login that can read.

You need the `talonsearch` command ([install it](install.md)) on a computer that reaches the database.

**1. Make the view.** Paste the one for [WordPress](#wordpress), [WooCommerce](#woocommerce) or [your own shop](#your-own-shop) into the SQL page of your database, such as phpMyAdmin.

**2. Say where it is.** In a new folder, save this as `talonsearch.json`:

```json talonsearch.json
{
  "indexes": {
    "site": {
      "fields": { "title": "title html", "code": "code", "body": "html", "more": "text" },
      "source": { "url": "$DATABASE_URL", "table": "site_search" }
    }
  }
}
```

`fields` says [what each column of the view is](fields.md).

**3. Look, then start.** Use the address of your database. For WordPress, its parts are in `wp-config.php`.

```bash
export DATABASE_URL='mysql://user:password@127.0.0.1:3306/wordpress'
talonsearch check
talonsearch serve
```

`check` changes nothing and shows three rows as they will be found. Then search from a second terminal:

```bash
curl 'http://127.0.0.1:7700/indexes/site/search?q=hello&include_docs=true'
```

That is all. For posts and products together, make two views with different names, and an index for each. Keep `serve` running under a supervisor such as systemd.

To change the time between two readings, put `"every": "10s"` beside `table`. That is fine up to about 10,000 rows. When a reading takes several seconds, leave a few minutes.

## WordPress

```sql
CREATE VIEW site_search AS
SELECT p.ID AS id, p.post_title AS title, p.post_name AS code, p.post_content AS body,
  (SELECT GROUP_CONCAT(t.name SEPARATOR ' ') FROM wp_term_relationships r
    JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id
    JOIN wp_terms t ON t.term_id = x.term_id
    WHERE r.object_id = p.ID AND x.taxonomy IN ('category', 'post_tag')) AS more
FROM wp_posts p
WHERE p.post_type IN ('post', 'page') AND p.post_status = 'publish' AND p.post_password = ''
```

For custom fields, add this line before `FROM wp_posts`, with a comma before it, and add `"fields": "text"` to `fields` in step 2:

```sql
  (SELECT GROUP_CONCAT(m.meta_value SEPARATOR ' ') FROM wp_postmeta m
    WHERE m.post_id = p.ID AND m.meta_key IN ('subtitle', 'speaker')) AS fields
```

## WooCommerce

Finds products by name, text, category, tag, and SKU, also the SKUs of variations.

```sql
CREATE VIEW site_search AS
SELECT p.ID AS id, p.post_title AS title, CONCAT(p.post_excerpt, ' ', p.post_content) AS body,
  CONCAT_WS(' ', (SELECT MAX(m.meta_value) FROM wp_postmeta m WHERE m.post_id = p.ID AND m.meta_key = '_sku'),
    (SELECT GROUP_CONCAT(m.meta_value SEPARATOR ' ') FROM wp_posts v JOIN wp_postmeta m ON m.post_id = v.ID AND m.meta_key = '_sku'
      WHERE v.post_parent = p.ID AND v.post_type = 'product_variation' AND v.post_status = 'publish')) AS code,
  (SELECT GROUP_CONCAT(t.name SEPARATOR ' ') FROM wp_term_relationships r
    JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id
    JOIN wp_terms t ON t.term_id = x.term_id
    WHERE r.object_id = p.ID AND x.taxonomy IN ('product_cat', 'product_tag', 'product_brand')) AS more
FROM wp_posts p
WHERE p.post_type = 'product' AND p.post_status = 'publish' AND p.post_password = ''
  AND NOT EXISTS (SELECT 1 FROM wp_term_relationships r
    JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id
    JOIN wp_terms t ON t.term_id = x.term_id
    WHERE r.object_id = p.ID AND x.taxonomy = 'product_visibility' AND t.slug = 'exclude-from-search')
```

## Your own shop

On PostgreSQL, with tables `products`, `variants`, `tags` and `product_tags`. The address begins with `postgres://`.

```sql
CREATE VIEW site_search AS
SELECT p.id, p.name AS title, p.description AS body,
  (SELECT string_agg(concat_ws(' ', v.sku, v.color), ' ') FROM variants v WHERE v.product_id = p.id) AS code,
  (SELECT string_agg(t.name, ' ') FROM product_tags l JOIN tags t ON t.id = l.tag_id WHERE l.product_id = p.id) AS more
FROM products p
WHERE p.active
```

**A view holds on to its columns.** PostgreSQL refuses to drop a column that a view uses, or to change its type. If updates of your program do that, make no view. Save the `SELECT` as `site_search.sql` beside `talonsearch.json`, and write `"query": "site_search.sql", "every": "1m"` in place of `"table": "site_search"`. The same helps where you may not make a view.

## What visitors must not find

Everyone who may search finds all that the view has. The views above leave out drafts, private posts, posts with a password, and products hidden from the shop's search. **They do not know the rules of plugins** for members or dealers, whose posts are `publish` like any other. Nor do they know what a shortcode hides within a post, or which custom fields are private. Add such a rule to `WHERE`, or leave the category or field out. Then search for a word that only a hidden post has.

## Within a second

Only if a minute is too long: name the tables of the view, each with its column that has the `id` of the view. This goes beside `table`:

```json
"follow": { "wp_posts": "ID", "wp_postmeta": "post_id", "wp_term_relationships": "object_id" }
```

`serve` then reads a post again as soon as one of its rows changes. What these columns do not tell, such as a renamed category or the SKU of a variation, is found when the whole view is read: every 15 minutes now, or as `every` says.

The database must send its changes, which takes an administrator and a restart. For MariaDB or MySQL, put this below `[mysqld]` in its configuration file:

```ini
server_id = 1
log_bin = binlog
binlog_format = ROW
binlog_row_image = FULL
```

The login needs `GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.*`, and `SELECT` on the tables. For PostgreSQL it is `ALTER SYSTEM SET wal_level = logical`, and a login with `REPLICATION`. Then run `talonsearch check`. It names each thing that is still missing, with what to type.
