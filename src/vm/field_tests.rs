use crate::{CallOptions, Engine, ErrorKind, Value};

#[test]
fn single_element_reads_avoid_the_cost_of_escaping_the_array() {
    let run = |read: &str| {
        let source = format!(
            r#"
class Node
  getter v: int
  def initialize(@v: int)
  end
end
class Bag
  @items: array<Node>
  def initialize
    @items = (0...128).map {{ |i| Node.new(i) }}
  end
  def sum -> int
    s = 0
    for i in 0...128
      {read}
    end
    s
  end
end
Bag.new.sum
"#
        );
        let result = Engine::new()
            .compile(&source)
            .unwrap()
            .run(CallOptions::default())
            .unwrap();
        assert_eq!(result.value.as_int(), Some(8128));
        result.stats.steps
    };
    let escape = run("all = @items\n      s += all.fetch(i).v");
    for read in ["s += @items.fetch(i).v", "s += @items[i].as(Node).v"] {
        let steps = run(read);
        assert!(steps < escape / 2, "{read}: {steps} steps vs {escape}");
    }
}

#[test]
fn field_reads_keep_the_original_receiver_across_replacement_and_collection() {
    let source = r#"
class Node
  getter v: int
  def initialize(@v: int)
  end
end
class Bag
  @items: array<Node>
  def initialize
    @items = [Node.new(1), Node.new(2)]
  end
  def replace -> int
    @items = [Node.new(3), Node.new(4)]
    0
  end
  def read(i: int) -> array<int>
    kept = @items.fetch(i)
    other = @items[0].as(Node)
    @items = [Node.new(5), Node.new(6)]
    old = @items
    a = @items.fetch(replace)
    @items = [Node.new(7)]
    b = @items[replace].as(Node)
    for j in 0...128
      Node.new(j)
    end
    [kept.v, other.v, old.fetch(i).v, a.v, b.v, @items.fetch(0).v]
  end
end
Bag.new.read(-1)
"#;
    let result = Engine::new()
        .compile(source)
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    let values: Vec<_> = result
        .value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_int().unwrap())
        .collect();
    assert_eq!(values, [2, 1, 6, 5, 7, 3]);
}

#[test]
fn field_reads_preserve_custom_dispatch_slices_and_missing_elements() {
    let source = r#"
class Custom
  def [](i: int) -> int
    i + 1
  end
  def fetch(i: int) -> int
    i + 2
  end
end
class Bag
  @custom: Custom = Custom.new
  @items: array<int> = [10, 20]
  def read(i: int) -> array<any>
    [@custom[i], @custom.fetch(i), @items[i], @items.fetch(i, 99), @items[0..1]]
  end
end
Bag.new.read(3)
"#;
    let result = Engine::new()
        .compile(source)
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    let items = result.value.as_array().unwrap();
    assert_eq!(items[0].as_int(), Some(4));
    assert_eq!(items[1].as_int(), Some(5));
    assert!(matches!(items[2].0, crate::value::Kind::Nil));
    assert_eq!(items[3].as_int(), Some(99));
    assert_eq!(
        items[4]
            .as_array()
            .unwrap()
            .iter()
            .map(Value::as_int)
            .collect::<Vec<_>>(),
        [Some(10), Some(20)]
    );
}

#[test]
fn missing_field_fetch_reports_the_lookup_position() {
    let source = "class Bag
  @items: array<int> = [1, 2]
  def read(i: int) -> int
    @items.fetch(i)
  end
end
Bag.new.read(-3)";
    let err = Engine::new()
        .compile(source)
        .unwrap()
        .run(CallOptions::default())
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Argument);
    assert_eq!(
        err.message,
        "array.fetch index -3 outside of array bounds: -2...2"
    );
    assert_eq!(err.offset, source.find("@items.fetch"));
}
