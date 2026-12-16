// Run the packaged Emscripten module using the same API as the Web Worker.
const assert = require('node:assert/strict');
const path = require('node:path');
const create = require(path.resolve(process.argv[2] || 'target/browser-site/browser.js'));

async function open() {
  const instance = await create();
  return (sql) => {
    const answer = JSON.parse(instance.ccall('execute_sql', 'string', ['string'], [sql]));
    assert.equal(answer.fatal, undefined);
    return answer.results;
  };
}

(async () => {
  const run = await open();
  const seed = run(`CREATE TABLE items(id INT PRIMARY KEY, label TEXT);
    INSERT INTO items VALUES (1, '中文;文本');
    SELECT * FROM items; -- trailing comment`);
  assert.equal(seed.length, 3);
  assert.deepEqual(seed[2].rows, [['1', '中文;文本']]);
  assert.deepEqual(run('BEGIN; DELETE FROM items; ROLLBACK; SELECT id FROM items;').at(-1).rows, [['1']]);
  assert.equal(run('BEGIN; SELECT 1 / 0;').at(-1).code, '22012');
  assert.equal(run('SELECT 1;')[0].code, '25P02');
  assert.deepEqual(run('ROLLBACK; SELECT 9007199254740993::bigint, NULL;').at(-1).rows, [
    ['9007199254740993', null],
  ]);
  const other = await open();
  assert.equal(other('SELECT * FROM items;')[0].code, '42P01');
  console.log('PASS SQL batches, transactions, diagnostics, values and instance isolation');
})().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
