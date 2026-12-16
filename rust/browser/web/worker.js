'use strict';
importScripts('browser.js');
const seed = `CREATE TABLE books (id INT PRIMARY KEY, title TEXT NOT NULL, author TEXT NOT NULL, category TEXT, price DECIMAL(8,2), stock INT);
INSERT INTO books VALUES (1,'三体','刘慈欣','科幻',39.80,128),(2,'活着','余华','文学',28.00,64),(3,'小王子','圣埃克苏佩里','童话',25.00,92),(4,'长安的荔枝','马伯庸','历史',45.00,56),(5,'球状闪电','刘慈欣','科幻',36.00,75),(6,'城南旧事','林海音','文学',32.00,48),(7,'银河系漫游指南','道格拉斯·亚当斯','科幻',42.00,30),(8,'边城','沈从文','文学',26.00,23);
CREATE TABLE orders (id INT PRIMARY KEY, book_id INT REFERENCES books(id), quantity INT);
INSERT INTO orders VALUES (1001,1,3),(1002,3,5),(1003,2,2),(1004,1,4),(1005,5,2),(1006,4,3),(1007,2,2);
`;
const schema = `SELECT table_name, column_name, data_type
    FROM information_schema.columns WHERE table_schema = 'public'
    ORDER BY table_name, ordinal_position`;
let engine;

function query(sql) {
  const answer = JSON.parse(engine.ccall('execute_sql', 'string', ['string'], [sql]));
  if (answer.fatal) throw Error(answer.fatal);
  return answer;
}

onmessage = async ({ data }) => {
  try {
    if (!engine) {
      engine = await createDatabase({
        locateFile: (name) => new URL(name, self.location.href).href,
      });
      const failure = query(seed).results.find((r) => r.error);
      if (failure) throw Error(failure.error);
    }
    const start = performance.now();
    const answer = query(data.sql);
    answer.ms = performance.now() - start;
    if (!answer.transaction) {
      const columns = query(schema).results[0];
      if (columns && !columns.error) answer.schema = columns.rows;
    }
    postMessage(answer);
  } catch (error) {
    postMessage({ fatal: String(error.message || error) });
  }
};
