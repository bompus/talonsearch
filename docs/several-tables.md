# Documents from several tables

Search a WordPress site, a WooCommerce shop or your own shop, where one product or post has its texts in several database tables, and find each change within a second.

You write one SQL query that puts a document together, and you name the tables it reads. `talonsearch serve` runs the query once, then follows those tables. When a row in one of them changes, it runs the query again for only the documents that the row belongs to.

- [WordPress](#wordpress): posts and pages with custom fields, categories and tags
- [WooCommerce](#woocommerce): products with SKUs, variations, prices and categories
- [Your own shop on PostgreSQL](#your-own-shop-on-postgresql): products, variants and tags
- [How to say which document a row belongs to](#follow)
- [When something is wrong](#when-something-is-wrong)

If you only want the index to be right every 15 minutes, leave `follow` out. Then you need none of the database settings below, and the whole query runs each time.

## WordPress

You need the `talonsearch` command ([install it](install.md)) on a computer that reaches the database, and someone who may change the database's settings. Shared hosting often does not allow that; then leave `follow` out.

### 1. Let the database send its changes

This is for MariaDB, or MySQL, once. Find the configuration file: often `/etc/mysql/mariadb.conf.d/50-server.cnf`, or `/etc/mysql/mysql.conf.d/mysqld.cnf`. Under `[mysqld]`, add:

```ini
server_id        = 1
log_bin          = binlog
binlog_format    = ROW
binlog_row_image = FULL
```

With MySQL, not MariaDB, add these two too:

```ini
gtid_mode                = ON
enforce_gtid_consistency = ON
```

Start the database again, for example with `sudo systemctl restart mariadb`. The site is away for a moment.

Then make a login that can read, and nothing else. Run this in the database as an administrator, with your own password in place of `choose-one`, and with the address that `talonsearch` connects from:

```sql
CREATE USER 'search'@'127.0.0.1' IDENTIFIED BY 'choose-one';
GRANT SELECT ON wordpress.* TO 'search'@'127.0.0.1';
GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.* TO 'search'@'127.0.0.1';
```

`wordpress` is the name of the database, and `wp_` below is the start of its table names. Both are in `wp-config.php`, as `DB_NAME` and `$table_prefix`.

### 2. Write the query

Work in a new, empty folder. Save this as `posts.sql`:

```sql posts.sql
SELECT p.ID AS id, p.post_title AS title, p.post_content AS body, p.post_type AS type, p.post_date AS date,
  (SELECT GROUP_CONCAT(m.meta_value SEPARATOR ' ') FROM wp_postmeta m
    WHERE m.post_id = p.ID AND m.meta_key IN ('subtitle', 'speaker')) AS fields,
  (SELECT GROUP_CONCAT(t.name SEPARATOR ' ') FROM wp_term_relationships r
    JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id
    JOIN wp_terms t ON t.term_id = x.term_id
    WHERE r.object_id = p.ID AND x.taxonomy IN ('category', 'post_tag')) AS tags
FROM wp_posts p
WHERE p.post_status = 'publish' AND p.post_password = '' AND p.post_type IN ('post', 'page')
```

It returns one row for each post, and must have a column `id`. Put the names of your custom fields in place of `subtitle` and `speaker`. To see which there are: `SELECT DISTINCT meta_key FROM wp_postmeta`. Everyone who may search can find all that the query returns. The last line leaves out drafts, private posts and posts with a password. Read [what else visitors may not see](#what-visitors-may-not-see) before you put the search on your site.

### 3. Describe the index

Save this as `talonsearch.json` in the same folder:

```json talonsearch.json
{
  "indexes": {
    "posts": {
      "fields": { "body": ["body", "fields", "tags"], "category": "type", "year": "date" },
      "html": ["title", "body"],
      "source": {
        "url": "$DATABASE_URL",
        "query": "posts.sql",
        "follow": {
          "wp_posts": "ID",
          "wp_postmeta": "post_id",
          "wp_term_relationships": "object_id",
          "wp_terms": {
            "column": "term_id",
            "find": "SELECT r.object_id FROM wp_term_relationships r JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id WHERE x.term_id IN ({ids})"
          }
        }
      }
    }
  }
}
```

`html` names what WordPress stores as HTML, so that tags such as `<p>` and signs such as `&amp;` are [not searched as words](fields.md#fields-that-hold-html).

`follow` names each table and its column with the ID of the post. A row in `wp_terms`, the names of categories and tags, has no such column. `find` is a query that gets the posts of a changed name.

### 4. Check it

```bash
export DATABASE_URL='mariadb://search:choose-one@127.0.0.1:3306/wordpress'
talonsearch check
```

For MySQL, begin the address with `mysql://`. `check` changes nothing. It shows three posts as they will be in the index, and under `follow`:

- `problems`: what must change first, each with the setting or statement for it. It must be empty.
- `one_document_ms`: how long reading one post takes, which happens after each change. A few milliseconds are good.
- `hints`: what you may want to know, such as a table that the query reads and `follow` does not name. For `wp_term_taxonomy` that is fine: WordPress counts posts in it, so following it would read all posts of a category again each time one is added. Which category a row stands for stays the same, unless a tool turns categories into tags. The daily comparison finds that.

MariaDB from version 11.4 encrypts connections with a certificate that it made itself. If `check` says `UnknownIssuer`, add `?sslmode=no-verify` to the address when the database is on the same computer. Over a network, give its certificate with `?sslrootcert=/path/to/ca.pem` instead.

### 5. Start it

```bash
talonsearch serve
```

It prints `following changes for posts` once all posts are in. Search from a second terminal:

```bash
curl 'http://127.0.0.1:7700/indexes/posts/search?q=hello&include_docs=true'
```

Now change a title in WordPress and search for it. Keep `serve` running under a supervisor such as systemd. After a stop it goes on where it was.

### What visitors may not see

WordPress says in `post_status` and `post_password` who may read a post. Plugins keep their own rules elsewhere, and the query above does not know them. Look for these on your site:

- **Posts for members only.** Such a post has the status `publish` like any other, and the plugin hides its text when the page is shown. Add its rule to the query. For Paid Memberships Pro, which restricts single posts, categories and tags, put this at the end of `posts.sql`:

  ```sql
  AND NOT EXISTS (SELECT 1 FROM wp_pmpro_memberships_pages g WHERE g.page_id = p.ID)
  AND NOT EXISTS (SELECT 1 FROM wp_pmpro_memberships_categories g
    JOIN wp_term_taxonomy x ON x.term_id = g.category_id
    JOIN wp_term_relationships r ON r.term_taxonomy_id = x.term_taxonomy_id
    WHERE r.object_id = p.ID)
  ```

  and this into `follow`:

  ```json
  "wp_pmpro_memberships_pages": "page_id",
  "wp_pmpro_memberships_categories": {
    "column": "category_id",
    "find": "SELECT r.object_id FROM wp_term_relationships r JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id WHERE x.term_id IN ({ids})"
  }
  ```

  Others keep their rules in `wp_postmeta`, in `wp_options` or in tables of their own. If a rule cannot be written in SQL, leave out the whole post type or category.

- **Parts of a post.** A shortcode or block can show a paragraph to members only, or by date. Its text is in `post_content`, so it is found. Leave such posts out, or take `p.post_content` out of the query.
- **Custom fields.** Name only fields that the site shows to everyone. Prices for dealers, addresses and notes are often fields too.
- **Posts that a plugin keeps out of search,** such as those marked "noindex" for Google. They are public, but you may not want them found.

Then search for a word that only a hidden post has. There must be no result.

## WooCommerce

Do steps 1, 4 and 5 as for WordPress. This query finds a product by its name, description, SKU, categories, tags and brand, and by the SKUs and attributes of its variations. Save it as `products.sql`:

```sql products.sql
SELECT p.ID AS id, p.post_title AS title, p.post_content AS description, p.post_excerpt AS summary,
  (SELECT GROUP_CONCAT(m.meta_value SEPARATOR ' ') FROM wp_postmeta m
    WHERE m.post_id = p.ID AND m.meta_key = '_sku') AS sku,
  (SELECT GROUP_CONCAT(m.meta_value SEPARATOR ' ') FROM wp_posts v JOIN wp_postmeta m ON m.post_id = v.ID
    WHERE v.post_parent = p.ID AND v.post_type = 'product_variation' AND v.post_status = 'publish'
      AND (m.meta_key = '_sku' OR m.meta_key LIKE 'attribute_%')) AS variations,
  (SELECT MIN(m.meta_value + 0) FROM wp_postmeta m
    WHERE m.post_id = p.ID AND m.meta_key = '_price' AND m.meta_value <> '') AS price,
  (SELECT MAX(m.meta_value) FROM wp_postmeta m
    WHERE m.post_id = p.ID AND m.meta_key = '_stock_status') AS stock,
  (SELECT GROUP_CONCAT(t.name SEPARATOR ' ') FROM wp_term_relationships r
    JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id
    JOIN wp_terms t ON t.term_id = x.term_id
    WHERE r.object_id = p.ID AND x.taxonomy IN ('product_cat', 'product_tag', 'product_brand')) AS terms
FROM wp_posts p
WHERE p.post_status = 'publish' AND p.post_password = '' AND p.post_type = 'product'
  AND NOT EXISTS (SELECT 1 FROM wp_term_relationships r
    JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id
    JOIN wp_terms t ON t.term_id = x.term_id
    WHERE r.object_id = p.ID AND x.taxonomy = 'product_visibility' AND t.slug = 'exclude-from-search')
```

And this as `talonsearch.json`:

```json talonsearch.json
{
  "indexes": {
    "products": {
      "fields": {
        "code": ["sku", "variations"],
        "body": ["summary", "description", "terms"],
        "status": "stock"
      },
      "html": ["title", "summary", "description"],
      "stored": ["price"],
      "source": {
        "url": "$DATABASE_URL",
        "query": "products.sql",
        "follow": {
          "wp_posts": ["ID", "post_parent"],
          "wp_postmeta": {
            "column": "post_id",
            "find": "SELECT ID FROM wp_posts WHERE ID IN ({ids}) UNION SELECT post_parent FROM wp_posts WHERE ID IN ({ids})"
          },
          "wp_term_relationships": "object_id",
          "wp_terms": {
            "column": "term_id",
            "find": "SELECT r.object_id FROM wp_term_relationships r JOIN wp_term_taxonomy x ON x.term_taxonomy_id = r.term_taxonomy_id WHERE x.term_id IN ({ids})"
          }
        }
      }
    }
  }
}
```

The last lines leave out products with a password, and those whose catalogue visibility is "Shop only" or "Hidden". To leave out what is sold out too, as the WooCommerce setting for that does, write `t.slug IN ('exclude-from-search', 'outofstock')`. Plugins that sell to members or dealers only, or hide prices, have [rules of their own](#what-visitors-may-not-see) here too.

A variation is a row of `wp_posts` of its own, with its product in `post_parent`. So `wp_posts` names two columns, and `find` for `wp_postmeta` gets both the post that a field belongs to and the product above it.

`stock` can be filtered on, for example with `"filter": {"stock": "instock"}`. `price` comes back with each result and is not searched. To have posts and products, put both indexes in one `talonsearch.json`.

## Your own shop on PostgreSQL

Say you have these tables:

```sql
CREATE TABLE products (id bigint PRIMARY KEY, name text, description text, price numeric, active boolean);
CREATE TABLE variants (id bigint PRIMARY KEY, product_id bigint, sku text, color text);
CREATE TABLE tags (id bigint PRIMARY KEY, name text);
CREATE TABLE product_tags (product_id bigint, tag_id bigint, PRIMARY KEY (product_id, tag_id));
CREATE INDEX ON variants (product_id);
```

**1. Let PostgreSQL send its changes.** Run this as an administrator, then start PostgreSQL again. On a hosted database, set `wal_level`, or "logical replication", in its control panel.

```sql
ALTER SYSTEM SET wal_level = logical;
```

**2. Have it say what a deleted row was.** By default PostgreSQL only sends the `id` of a deleted variant, not its product. Run this once for each table whose primary key does not have the column that `follow` names:

```sql
ALTER TABLE variants REPLICA IDENTITY FULL;
```

It makes the server's log somewhat larger. `check` names each table that needs it.

**3. Make a login.** It must own the tables, or an administrator makes the publication for it, as here:

```sql
CREATE ROLE search LOGIN REPLICATION PASSWORD 'choose-one';
GRANT SELECT ON products, variants, tags, product_tags TO search;
CREATE PUBLICATION talonsearch FOR TABLE products, variants, tags, product_tags;
```

**4. Write the query,** as `shop.sql`:

```sql shop.sql
SELECT p.id, p.name AS title, p.description, p.price,
  (SELECT string_agg(concat_ws(' ', v.sku, v.color), ' ') FROM variants v WHERE v.product_id = p.id) AS variants,
  (SELECT string_agg(t.name, ' ') FROM product_tags l JOIN tags t ON t.id = l.tag_id WHERE l.product_id = p.id) AS tags
FROM products p
WHERE p.active
```

**5. Describe the index,** as `talonsearch.json`:

```json talonsearch.json
{
  "indexes": {
    "products": {
      "fields": { "code": "variants", "body": ["description", "tags"] },
      "stored": ["price"],
      "source": {
        "url": "$DATABASE_URL",
        "query": "shop.sql",
        "follow": {
          "products": "id",
          "variants": "product_id",
          "product_tags": "product_id",
          "tags": {
            "column": "id",
            "find": "SELECT product_id FROM product_tags WHERE tag_id IN ({ids})"
          }
        }
      }
    }
  }
}
```

Then check and start it as in steps 4 and 5 for WordPress, with `DATABASE_URL='postgres://search:choose-one@127.0.0.1:5432/shop'`.

## Follow

`follow` has an entry for each table that the query reads. There are three ways to say which documents a row belongs to:

| Written as                                                  | When                                                             |
| ----------------------------------------------------------- | ---------------------------------------------------------------- |
| `"variants": "product_id"`                                  | The column has the ID of the document                            |
| `"wp_posts": ["ID", "post_parent"]`                         | The document can be in one of several columns                    |
| `"tags": {"column": "id", "find": "SELECT ... IN ({ids})"}` | No column has it. The query returns the IDs, in its first column |

In `find`, `{ids}` stands for the values of `column` in the rows that changed.

- **`find` for a table reads other tables, not that one.** After a change the database no longer has what a row said before. When `find` reads the changed table itself, everything is compared after each change or deletion there.
- **Every table counts.** `serve` does not notice a change in a table that `follow` does not name.
- **Once a day everything is compared,** which finds what was not noticed. `"every": "6h"` beside `follow` does it more often. During that time changes wait, for as long as the whole query takes.
- **Changes that the database makes by itself.** When a foreign key deletes or changes rows (`ON DELETE CASCADE`), MariaDB does not say so, nor does MySQL before 9.6. A deleted document is found all the same, if `follow` names its table. Anything else is found by the daily comparison.
- **Which queries are quick.** The database must be able to look up one ID. A subquery for each field, as above, does that. So does joining the tables directly with `GROUP BY`. Queries with `WITH`, `DISTINCT`, `LIMIT`, window functions or grouped subqueries in a join often read everything each time. `check` tells you.
- **`id` must be a plain column,** not one that is put together, such as `CONCAT('post-', ID)`.
- **A view** cannot be followed. Name the tables behind it. The query can read from it.

`query` takes the SQL itself, or the name of a file that ends in `.sql`, beside `talonsearch.json`.

## When something is wrong

Run `talonsearch check` first. It names the setting, right or table that is missing.

- **A change is not found.** Is its table in `follow`? Does `talonsearch serve` still run, and is the index missing from `stale` in `curl http://127.0.0.1:7700/health`?
- **`the query returns the ID ... more than once`.** A join without `GROUP BY` gives a row for each variant or field. Use a subquery for each field, as above. Until then that document stays as it was, and `/health` lists the index as stale.
- **`MySQL must run with GTIDs`.** Set `gtid_mode` and `enforce_gtid_consistency` as in step 1. Without them, MySQL does not tell when others can see a change, and `serve` could keep an old text.
- **`this server's binlog has only what is written here`.** The database is a replica, or a node of a Galera cluster. Set `log_slave_updates = ON` there, or connect to the server that takes the writes.
- **You cannot change the database's settings.** Remove `follow`. The query then runs every 15 minutes, or as `every` says.

More about sources is in [`talonsearch.json`](config.md), and more messages are in [Troubleshooting](troubleshooting.md).
